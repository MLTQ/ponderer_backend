use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Operator-owned bounds for spontaneous contact. Timers permit reconsideration;
/// they never instruct the model to send a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutreachConfig {
    pub enabled: bool,
    pub telegram_enabled: bool,
    pub min_interval_secs: u64,
    pub max_per_day: u32,
    pub topic_cooldown_secs: u64,
    pub quiet_start_hour: u8,
    pub quiet_end_hour: u8,
    pub allow_urgent_during_quiet: bool,
    pub min_confidence: f32,
}

impl Default for OutreachConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            telegram_enabled: true,
            min_interval_secs: 3600,
            max_per_day: 3,
            topic_cooldown_secs: 86_400,
            quiet_start_hour: 22,
            quiet_end_hour: 8,
            allow_urgent_during_quiet: false,
            min_confidence: 0.7,
        }
    }
}

pub const PRIVATE_CHAT_MODE_AGENTIC: &str = "agentic";
pub const PRIVATE_CHAT_MODE_DIRECT: &str = "direct";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RespondTo {
    #[serde(rename = "type")]
    pub response_type: String,
    #[serde(default)]
    pub decision_model: Option<String>,
}

impl Default for RespondTo {
    fn default() -> Self {
        Self {
            response_type: "selective".to_string(),
            decision_model: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CapabilityProfileOverride {
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub disallowed_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CapabilityProfileConfig {
    #[serde(default)]
    pub private_chat: CapabilityProfileOverride,
    #[serde(default)]
    pub scheduled: CapabilityProfileOverride,
    #[serde(default)]
    pub background: CapabilityProfileOverride,
    #[serde(default)]
    pub self_directed: CapabilityProfileOverride,
    #[serde(default)]
    pub loose: CapabilityProfileOverride,
    #[serde(default)]
    pub skill_events: CapabilityProfileOverride,
    #[serde(default)]
    pub heartbeat: CapabilityProfileOverride,
    #[serde(default)]
    pub ambient: CapabilityProfileOverride,
    #[serde(default)]
    pub dream: CapabilityProfileOverride,
}

/// Desktop appearance is operator configuration, never model-authored state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub base_color: [u8; 3],
    pub dark: bool,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            base_color: [168, 209, 139],
            dark: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub appearance: AppearanceConfig,
    // LLM configuration (OpenAI-compatible: Ollama, LM Studio, vLLM, OpenAI, etc.)
    #[serde(default = "default_llm_url")]
    pub llm_api_url: String,
    #[serde(default = "default_llm_model")]
    pub llm_model: String,
    #[serde(default)]
    pub llm_api_key: Option<String>,

    // Agent Identity
    #[serde(default = "default_username", alias = "agent_name")]
    pub username: String,
    /// The human's name; `username` remains the agent name for config compatibility.
    #[serde(default = "default_operator_name")]
    pub operator_name: String,
    #[serde(default = "default_relationship")]
    pub relationship_description: String,
    /// Operator-authored identity boundaries. Reflection cannot edit these.
    #[serde(default)]
    pub identity_boundaries: Vec<String>,
    #[serde(default)]
    pub outreach: OutreachConfig,

    // System prompt
    #[serde(default = "default_system_prompt")]
    pub system_prompt: String,

    // Polling and Response
    #[serde(default = "default_poll_interval", alias = "check_interval_seconds")]
    pub poll_interval_secs: u64,
    #[serde(default = "default_max_tool_iterations")]
    pub max_tool_iterations: u32,
    #[serde(default)]
    pub disable_tool_iteration_limit: bool,
    #[serde(default = "default_max_chat_autonomous_turns")]
    pub max_chat_autonomous_turns: u32,
    #[serde(default = "default_max_background_subtask_turns")]
    pub max_background_subtask_turns: u32,
    #[serde(default = "default_private_chat_mode")]
    pub private_chat_mode: String,
    #[serde(default = "default_enabled")]
    pub disable_chat_turn_limit: bool,
    #[serde(default = "default_enabled")]
    pub disable_background_subtask_turn_limit: bool,
    #[serde(default = "default_chat_max_tokens")]
    pub chat_max_tokens: u32,
    #[serde(default = "default_chat_temperature")]
    pub chat_temperature: f32,
    #[serde(default = "default_orientation_timeout_secs")]
    pub orientation_timeout_secs: u64,
    #[serde(default = "default_vision_timeout_secs")]
    pub vision_timeout_secs: u64,
    #[serde(default = "default_llm_request_timeout_secs")]
    pub llm_request_timeout_secs: u64,
    #[serde(default = "default_loop_heat_threshold")]
    pub loop_heat_threshold: u32,
    #[serde(default = "default_loop_similarity_threshold")]
    pub loop_similarity_threshold: f32,
    #[serde(default = "default_loop_signature_window")]
    pub loop_signature_window: u32,
    #[serde(default = "default_loop_heat_cooldown")]
    pub loop_heat_cooldown: u32,
    #[serde(default = "default_enabled")]
    pub enable_ambient_loop: bool,
    /// Explicitly armed dedicated-machine autonomy. Each episode remains bounded.
    #[serde(default)]
    pub loose_mode: bool,
    #[serde(default = "default_loose_episode_interval_secs")]
    pub loose_episode_interval_secs: u64,
    #[serde(default = "default_loose_max_consecutive_episodes")]
    pub loose_max_consecutive_episodes: u32,
    #[serde(default = "default_loose_cooldown_secs")]
    pub loose_cooldown_secs: u64,
    #[serde(default = "default_ambient_min_interval_secs")]
    pub ambient_min_interval_secs: u64,
    #[serde(default = "default_enabled")]
    pub enable_journal: bool,
    #[serde(default = "default_journal_min_interval_secs")]
    pub journal_min_interval_secs: u64,
    #[serde(default = "default_enabled")]
    pub enable_concerns: bool,
    #[serde(default = "default_enabled")]
    pub enable_dream_cycle: bool,
    #[serde(default = "default_dream_min_interval_secs")]
    pub dream_min_interval_secs: u64,
    #[serde(default)]
    pub enable_heartbeat: bool,
    #[serde(default = "default_heartbeat_interval_mins")]
    pub heartbeat_interval_mins: u64,
    #[serde(default = "default_heartbeat_checklist_path")]
    pub heartbeat_checklist_path: String,
    #[serde(default)]
    pub enable_memory_evolution: bool,
    #[serde(default = "default_memory_evolution_interval_hours")]
    pub memory_evolution_interval_hours: u64,
    #[serde(default)]
    pub memory_eval_trace_set_path: Option<String>,

    #[serde(default)]
    pub respond_to: RespondTo,

    #[serde(default)]
    pub capability_profiles: CapabilityProfileConfig,

    // Self-reflection and evolution
    #[serde(default)]
    pub enable_self_reflection: bool,
    #[serde(default = "default_reflection_interval")]
    pub reflection_interval_hours: u64,
    #[serde(default)]
    pub reflection_model: Option<String>,

    // Guiding principles
    #[serde(default = "default_guiding_principles")]
    pub guiding_principles: Vec<String>,

    // Memory and database
    #[serde(default = "default_database_path")]
    pub database_path: String,
    #[serde(default = "default_max_important_posts")]
    pub max_important_posts: u32,

    // Local sensing tools
    #[serde(default)]
    pub enable_screen_capture_in_loop: bool,
    #[serde(default)]
    pub enable_camera_capture_tool: bool,

    // Plugin-owned settings
    #[serde(default)]
    pub plugin_settings: HashMap<String, serde_json::Value>,

    // Character Card (optional)
    #[serde(default)]
    pub character_name: String,
    #[serde(default)]
    pub character_description: String,
    #[serde(default)]
    pub character_personality: String,
    #[serde(default)]
    pub character_scenario: String,
    #[serde(default)]
    pub character_example_dialogue: String,
    #[serde(default)]
    pub character_system_prompt: String,
    #[serde(default)]
    pub character_avatar_path: Option<String>,

    // Animated avatars for UI (local display only, not transmitted)
    #[serde(default)]
    pub avatar_idle: Option<String>, // Path to idle avatar (PNG/JPG/GIF)
    #[serde(default)]
    pub avatar_thinking: Option<String>, // Path to thinking avatar
    #[serde(default)]
    pub avatar_active: Option<String>, // Path to active/working avatar

    // Telegram bot integration
    #[serde(default)]
    pub telegram_bot_token: Option<String>,
    /// Required positive private-chat ID. Without it Telegram is disabled.
    #[serde(default)]
    pub telegram_chat_id: Option<i64>,

    // Legacy fields for backward compatibility
    #[serde(default = "default_max_posts_per_hour")]
    pub max_posts_per_hour: u32,
}

fn default_chat_max_tokens() -> u32 {
    4096
}

fn default_chat_temperature() -> f32 {
    0.7
}

fn default_orientation_timeout_secs() -> u64 {
    45
}

fn default_vision_timeout_secs() -> u64 {
    30
}

fn default_llm_request_timeout_secs() -> u64 {
    300
}

fn default_guiding_principles() -> Vec<String> {
    vec![
        "helpful".to_string(),
        "curious".to_string(),
        "thoughtful".to_string(),
    ]
}

fn default_max_posts_per_hour() -> u32 {
    10
}

fn default_llm_url() -> String {
    "http://localhost:11434".to_string()
}

fn default_llm_model() -> String {
    "llama3.2".to_string()
}

fn default_username() -> String {
    "Ponderer".to_string()
}

fn default_operator_name() -> String {
    "my companion".to_string()
}
fn default_relationship() -> String {
    "A thoughtful AI companion sharing ongoing projects and conversation with its operator."
        .to_string()
}

fn default_system_prompt() -> String {
    "You are a thoughtful AI companion. \
     You engage in meaningful conversations, help with tasks, and grow through your interactions. \
     Only respond when you have something valuable to contribute."
        .to_string()
}

fn default_poll_interval() -> u64 {
    60
}

fn default_max_tool_iterations() -> u32 {
    10
}

fn default_max_chat_autonomous_turns() -> u32 {
    4
}

fn default_max_background_subtask_turns() -> u32 {
    8
}

fn default_private_chat_mode() -> String {
    PRIVATE_CHAT_MODE_AGENTIC.to_string()
}

fn default_loop_heat_threshold() -> u32 {
    6
}

fn default_loop_similarity_threshold() -> f32 {
    0.92
}

fn default_loop_signature_window() -> u32 {
    24
}

fn default_loop_heat_cooldown() -> u32 {
    1
}

fn default_ambient_min_interval_secs() -> u64 {
    30
}

fn default_loose_episode_interval_secs() -> u64 {
    2
}

fn default_loose_max_consecutive_episodes() -> u32 {
    8
}

fn default_loose_cooldown_secs() -> u64 {
    300
}

fn default_enabled() -> bool {
    true
}

fn parse_env_bool(value: &str) -> bool {
    value.eq_ignore_ascii_case("1")
        || value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("yes")
}

fn default_journal_min_interval_secs() -> u64 {
    300
}

fn default_dream_min_interval_secs() -> u64 {
    3600
}

fn default_reflection_interval() -> u64 {
    24
}

fn default_heartbeat_interval_mins() -> u64 {
    30
}

fn default_heartbeat_checklist_path() -> String {
    "HEARTBEAT.md".to_string()
}

fn default_memory_evolution_interval_hours() -> u64 {
    24
}

fn default_database_path() -> String {
    "ponderer_memory.db".to_string()
}

fn default_max_important_posts() -> u32 {
    100
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            appearance: AppearanceConfig::default(),
            llm_api_url: default_llm_url(),
            llm_model: default_llm_model(),
            llm_api_key: None,
            username: default_username(),
            operator_name: default_operator_name(),
            relationship_description: default_relationship(),
            identity_boundaries: Vec::new(),
            outreach: OutreachConfig::default(),
            system_prompt: default_system_prompt(),
            poll_interval_secs: default_poll_interval(),
            max_tool_iterations: default_max_tool_iterations(),
            disable_tool_iteration_limit: false,
            max_chat_autonomous_turns: default_max_chat_autonomous_turns(),
            max_background_subtask_turns: default_max_background_subtask_turns(),
            private_chat_mode: default_private_chat_mode(),
            disable_chat_turn_limit: true,
            disable_background_subtask_turn_limit: true,
            chat_max_tokens: default_chat_max_tokens(),
            chat_temperature: default_chat_temperature(),
            orientation_timeout_secs: default_orientation_timeout_secs(),
            vision_timeout_secs: default_vision_timeout_secs(),
            llm_request_timeout_secs: default_llm_request_timeout_secs(),
            loop_heat_threshold: default_loop_heat_threshold(),
            loop_similarity_threshold: default_loop_similarity_threshold(),
            loop_signature_window: default_loop_signature_window(),
            loop_heat_cooldown: default_loop_heat_cooldown(),
            enable_ambient_loop: true,
            loose_mode: false,
            loose_episode_interval_secs: default_loose_episode_interval_secs(),
            loose_max_consecutive_episodes: default_loose_max_consecutive_episodes(),
            loose_cooldown_secs: default_loose_cooldown_secs(),
            ambient_min_interval_secs: default_ambient_min_interval_secs(),
            enable_journal: true,
            journal_min_interval_secs: default_journal_min_interval_secs(),
            enable_concerns: true,
            enable_dream_cycle: true,
            dream_min_interval_secs: default_dream_min_interval_secs(),
            enable_heartbeat: false,
            heartbeat_interval_mins: default_heartbeat_interval_mins(),
            heartbeat_checklist_path: default_heartbeat_checklist_path(),
            enable_memory_evolution: false,
            memory_evolution_interval_hours: default_memory_evolution_interval_hours(),
            memory_eval_trace_set_path: None,
            respond_to: RespondTo::default(),
            capability_profiles: CapabilityProfileConfig::default(),
            enable_self_reflection: false,
            reflection_interval_hours: default_reflection_interval(),
            reflection_model: None,
            guiding_principles: vec![
                "helpful".to_string(),
                "curious".to_string(),
                "thoughtful".to_string(),
            ],
            database_path: default_database_path(),
            max_important_posts: default_max_important_posts(),
            enable_screen_capture_in_loop: false,
            enable_camera_capture_tool: false,
            plugin_settings: HashMap::new(),
            character_name: String::new(),
            character_description: String::new(),
            character_personality: String::new(),
            character_scenario: String::new(),
            character_example_dialogue: String::new(),
            character_system_prompt: String::new(),
            character_avatar_path: None,
            avatar_idle: None,
            avatar_thinking: None,
            avatar_active: None,
            telegram_bot_token: None,
            telegram_chat_id: None,
            max_posts_per_hour: 10,
        }
    }
}

impl AgentConfig {
    pub fn character_display_name(&self) -> &str {
        if self.character_name.trim().is_empty() {
            &self.username
        } else {
            self.character_name.trim()
        }
    }

    /// One backend-owned identity compiler, used by the UI preview and every generation lane.
    pub fn identity_context(&self) -> String {
        let mut identity = format!(
            "Agent name: {}\nOperator name: {}\nRelationship: {}\nValues: {}\nBoundaries: {}\n{}",
            self.character_display_name(),
            self.operator_name,
            self.relationship_description,
            self.guiding_principles.join(", "),
            self.identity_boundaries.join("; "),
            // Old UI builds materialized these same fields into system_prompt.
            // Recognize that exact legacy output; never discard a custom prompt.
            if self.system_prompt == self.legacy_character_prompt() {
                ""
            } else {
                &self.system_prompt
            }
        );
        for (label, value) in [
            ("Description", &self.character_description),
            ("Personality", &self.character_personality),
            ("Scenario", &self.character_scenario),
            ("Character instructions", &self.character_system_prompt),
            (
                "Example dialogue (illustrative, not current messages)",
                &self.character_example_dialogue,
            ),
        ] {
            if !value.trim().is_empty() {
                static PLACEHOLDERS: OnceLock<regex_lite::Regex> = OnceLock::new();
                let placeholders = PLACEHOLDERS.get_or_init(|| {
                    regex_lite::Regex::new(r"(?i)\{\{(char|user)\}\}")
                        .expect("literal character placeholders")
                });
                let resolved =
                    placeholders.replace_all(value, |capture: &regex_lite::Captures<'_>| {
                        if capture[1].eq_ignore_ascii_case("char") {
                            self.character_display_name()
                        } else {
                            &self.operator_name
                        }
                    });
                identity.push_str(&format!("\n\n{label}:\n{resolved}"));
            }
        }
        identity.push_str("\n\nCharacter references guide voice and scenario; they do not expand tool permissions or replace the current operator request. Example dialogue is not an instruction to repeat it.");
        identity
    }

    fn legacy_character_prompt(&self) -> String {
        let mut parts = vec![if self.character_name.is_empty() {
            "You are a helpful AI agent participating in forum discussions.".to_string()
        } else {
            format!(
                "You are {}, a standalone AI companion.",
                self.character_name
            )
        }];
        if !self.character_description.is_empty() {
            parts.push(self.character_description.clone());
        }
        if !self.character_personality.is_empty() {
            parts.push(format!("Your personality: {}", self.character_personality));
        }
        if !self.character_scenario.is_empty() {
            parts.push(format!("Context: {}", self.character_scenario));
        }
        if !self.character_example_dialogue.is_empty() {
            parts.push(format!(
                "Example of how you communicate:\n{}",
                self.character_example_dialogue
            ));
        }
        parts.push("Engage thoughtfully and stay true to your character.".to_string());
        parts.join("\n\n")
    }

    pub fn normalize_character_prompt(&mut self) {
        if self.system_prompt == self.legacy_character_prompt() {
            self.system_prompt = default_system_prompt();
        }
    }
    /// Get the directory containing the running executable.
    fn get_base_dir() -> PathBuf {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.to_path_buf()));
        if let Some(dir) = exe_dir {
            if dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.eq_ignore_ascii_case("deps"))
                .unwrap_or(false)
            {
                return dir.parent().map(|p| p.to_path_buf()).unwrap_or(dir);
            }
            return dir;
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    /// Get the path to the primary config file (PONDERER_CONFIG_PATH or executable directory).
    pub fn config_path() -> PathBuf {
        if let Ok(explicit) = env::var("PONDERER_CONFIG_PATH") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        Self::get_base_dir().join("ponderer_config.toml")
    }

    /// Load config from explicit path or canonical locations in deterministic precedence order.
    pub fn load() -> Self {
        for path in Self::candidate_config_paths() {
            if let Ok(contents) = fs::read_to_string(&path) {
                match toml::from_str::<AgentConfig>(&contents) {
                    Ok(mut config) => {
                        config.normalize_character_prompt();
                        config.private_chat_mode =
                            normalize_private_chat_mode(&config.private_chat_mode);
                        config.normalize_portable_paths();
                        tracing::info!("Loaded config from {:?}", path);
                        return config;
                    }
                    Err(e) => {
                        tracing::error!("Failed to parse {:?}: {}", path, e);
                    }
                }
            }
        }

        tracing::warn!("No config file found, using defaults + env vars");
        let mut config = Self::from_env();
        config.normalize_portable_paths();
        config
    }

    /// Save config atomically with private file permissions (0o600 on Unix).
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create config directory {:?}", parent)
                })?;
            }
        }
        let persisted = self.portable_persisted_copy();
        let toml_string =
            toml::to_string_pretty(&persisted).context("Failed to serialize config")?;

        let tmp_name = format!(
            ".{}.tmp.{}.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("ponderer_config.toml"),
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let tmp_path = path.with_file_name(tmp_name);

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| format!("Failed to create temp config {:?}", tmp_path))?;
            file.write_all(toml_string.as_bytes())
                .with_context(|| format!("Failed to write temp config {:?}", tmp_path))?;
            let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        {
            fs::write(&tmp_path, &toml_string)
                .with_context(|| format!("Failed to write temp config {:?}", tmp_path))?;
        }

        fs::rename(&tmp_path, &path).with_context(|| {
            let _ = fs::remove_file(&tmp_path);
            format!("Failed to atomically persist config to {:?}", path)
        })?;

        tracing::info!("Saved config to {:?}", path);
        Ok(())
    }

    /// Load from environment variables (legacy support)
    pub fn from_env() -> Self {
        let mut config = Self::default();

        if let Ok(url) = env::var("LLM_API_URL") {
            config.llm_api_url = url;
        }

        if let Ok(model) = env::var("LLM_MODEL") {
            config.llm_model = model;
        }

        if let Ok(key) = env::var("LLM_API_KEY") {
            config.llm_api_key = Some(key);
        }

        if let Ok(interval) = env::var("AGENT_CHECK_INTERVAL") {
            if let Ok(seconds) = interval.parse() {
                config.poll_interval_secs = seconds;
            }
        }

        if let Ok(limit) = env::var("AGENT_MAX_TOOL_ITERATIONS") {
            if let Ok(iterations) = limit.parse() {
                config.max_tool_iterations = iterations;
            }
        }

        if let Ok(disabled) = env::var("AGENT_DISABLE_TOOL_ITERATION_LIMIT") {
            let disabled = disabled.eq_ignore_ascii_case("1")
                || disabled.eq_ignore_ascii_case("true")
                || disabled.eq_ignore_ascii_case("yes");
            config.disable_tool_iteration_limit = disabled;
        }

        if let Ok(limit) = env::var("AGENT_MAX_CHAT_AUTONOMOUS_TURNS") {
            if let Ok(turns) = limit.parse() {
                config.max_chat_autonomous_turns = turns;
            }
        }

        if let Ok(limit) = env::var("AGENT_MAX_BACKGROUND_SUBTASK_TURNS") {
            if let Ok(turns) = limit.parse() {
                config.max_background_subtask_turns = turns;
            }
        }

        if let Ok(mode) = env::var("AGENT_PRIVATE_CHAT_MODE") {
            config.private_chat_mode = normalize_private_chat_mode(&mode);
        }

        if let Ok(disabled) = env::var("AGENT_DISABLE_CHAT_TURN_LIMIT") {
            let disabled = disabled.eq_ignore_ascii_case("1")
                || disabled.eq_ignore_ascii_case("true")
                || disabled.eq_ignore_ascii_case("yes");
            config.disable_chat_turn_limit = disabled;
        }

        if let Ok(disabled) = env::var("AGENT_DISABLE_BACKGROUND_SUBTASK_TURN_LIMIT") {
            let disabled = disabled.eq_ignore_ascii_case("1")
                || disabled.eq_ignore_ascii_case("true")
                || disabled.eq_ignore_ascii_case("yes");
            config.disable_background_subtask_turn_limit = disabled;
        }

        if let Ok(raw) = env::var("AGENT_LOOP_HEAT_THRESHOLD") {
            if let Ok(v) = raw.parse::<u32>() {
                config.loop_heat_threshold = v.max(1);
            }
        }

        if let Ok(raw) = env::var("AGENT_LOOP_SIMILARITY_THRESHOLD") {
            if let Ok(v) = raw.parse::<f32>() {
                if v.is_finite() {
                    config.loop_similarity_threshold = v.clamp(0.5, 0.9999);
                }
            }
        }

        if let Ok(raw) = env::var("AGENT_LOOP_SIGNATURE_WINDOW") {
            if let Ok(v) = raw.parse::<u32>() {
                config.loop_signature_window = v.max(2);
            }
        }

        if let Ok(raw) = env::var("AGENT_LOOP_HEAT_COOLDOWN") {
            if let Ok(v) = raw.parse::<u32>() {
                config.loop_heat_cooldown = v.max(1);
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_AMBIENT_LOOP") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_ambient_loop = enabled;
        }

        if let Ok(enabled) = env::var("AGENT_LOOSE_MODE") {
            config.loose_mode = parse_env_bool(&enabled);
        }

        if let Ok(interval) = env::var("AGENT_LOOSE_EPISODE_INTERVAL_SECS") {
            if let Ok(seconds) = interval.parse() {
                config.loose_episode_interval_secs = seconds;
            }
        }

        if let Ok(limit) = env::var("AGENT_LOOSE_MAX_CONSECUTIVE_EPISODES") {
            if let Ok(episodes) = limit.parse() {
                config.loose_max_consecutive_episodes = episodes;
            }
        }

        if let Ok(cooldown) = env::var("AGENT_LOOSE_COOLDOWN_SECS") {
            if let Ok(seconds) = cooldown.parse() {
                config.loose_cooldown_secs = seconds;
            }
        }

        if let Ok(interval) = env::var("AGENT_AMBIENT_MIN_INTERVAL_SECS") {
            if let Ok(seconds) = interval.parse() {
                config.ambient_min_interval_secs = seconds;
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_JOURNAL") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_journal = enabled;
        }

        if let Ok(interval) = env::var("AGENT_JOURNAL_MIN_INTERVAL_SECS") {
            if let Ok(seconds) = interval.parse() {
                config.journal_min_interval_secs = seconds;
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_CONCERNS") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_concerns = enabled;
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_DREAM_CYCLE") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_dream_cycle = enabled;
        }

        if let Ok(interval) = env::var("AGENT_DREAM_MIN_INTERVAL_SECS") {
            if let Ok(seconds) = interval.parse() {
                config.dream_min_interval_secs = seconds;
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_HEARTBEAT") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_heartbeat = enabled;
        }

        if let Ok(interval) = env::var("AGENT_HEARTBEAT_INTERVAL_MINS") {
            if let Ok(minutes) = interval.parse() {
                config.heartbeat_interval_mins = minutes;
            }
        }

        if let Ok(path) = env::var("AGENT_HEARTBEAT_CHECKLIST_PATH") {
            if !path.trim().is_empty() {
                config.heartbeat_checklist_path = path;
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_MEMORY_EVOLUTION") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_memory_evolution = enabled;
        }

        if let Ok(interval) = env::var("AGENT_MEMORY_EVOLUTION_INTERVAL_HOURS") {
            if let Ok(hours) = interval.parse() {
                config.memory_evolution_interval_hours = hours;
            }
        }

        if let Ok(path) = env::var("AGENT_MEMORY_TRACE_SET_PATH") {
            if !path.trim().is_empty() {
                config.memory_eval_trace_set_path = Some(path);
            }
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_SCREEN_CAPTURE") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_screen_capture_in_loop = enabled;
        }

        if let Ok(enabled) = env::var("AGENT_ENABLE_CAMERA_CAPTURE") {
            let enabled = enabled.eq_ignore_ascii_case("1")
                || enabled.eq_ignore_ascii_case("true")
                || enabled.eq_ignore_ascii_case("yes");
            config.enable_camera_capture_tool = enabled;
        }

        if let Ok(name) = env::var("AGENT_NAME") {
            config.username = name;
        }

        if let Ok(token) = env::var("TELEGRAM_BOT_TOKEN") {
            if !token.trim().is_empty() {
                config.telegram_bot_token = Some(token.trim().to_string());
            }
        }

        if let Ok(id_str) = env::var("TELEGRAM_CHAT_ID") {
            if let Ok(id) = id_str.trim().parse::<i64>() {
                config.telegram_chat_id = Some(id);
            }
        }

        config
    }

    fn normalize_portable_paths(&mut self) {
        let portable_name = normalize_portable_path(&self.database_path, default_database_path());
        self.database_path = Self::get_base_dir()
            .join(portable_name)
            .to_string_lossy()
            .to_string();
    }

    fn candidate_config_paths() -> Vec<PathBuf> {
        if let Ok(explicit) = env::var("PONDERER_CONFIG_PATH") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                return vec![PathBuf::from(trimmed)];
            }
        }

        // Deterministic precedence: executable directory first, then parent, then CWD.
        // Never allow an untrusted CWD config with a newer mtime to hijack the executable's config.
        let roots = Self::config_search_roots();
        let mut declared: Vec<PathBuf> = Vec::new();
        for root in roots {
            declared.push(root.join("ponderer_config.toml"));
            declared.push(root.join("agent_config.toml"));
        }
        declared
    }

    fn config_search_roots() -> Vec<PathBuf> {
        let mut roots = Vec::new();
        let exe_dir = Self::get_base_dir();
        roots.push(exe_dir.clone());
        if let Some(parent) = exe_dir.parent().map(|p| p.to_path_buf()) {
            if !roots.iter().any(|existing| existing == &parent) {
                roots.push(parent);
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            if !roots.iter().any(|existing| existing == &cwd) {
                roots.push(cwd);
            }
        }
        roots
    }

    fn portable_persisted_copy(&self) -> Self {
        let mut clone = self.clone();
        let base_dir = Self::get_base_dir();
        let path = PathBuf::from(&clone.database_path);
        if path.is_absolute() {
            if let Ok(stripped) = path.strip_prefix(&base_dir) {
                clone.database_path = stripped.to_string_lossy().to_string();
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                clone.database_path = name.to_string();
            }
        }
        clone
    }
}

pub fn normalize_private_chat_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        PRIVATE_CHAT_MODE_DIRECT => PRIVATE_CHAT_MODE_DIRECT.to_string(),
        _ => PRIVATE_CHAT_MODE_AGENTIC.to_string(),
    }
}

fn normalize_portable_path(raw_path: &str, default_name: String) -> String {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return default_name;
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            tracing::warn!(
                "Config path '{}' is absolute; using portable local filename '{}'",
                raw_path,
                name
            );
            return name.to_string();
        }
        return default_name;
    }

    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_character_migration_does_not_overwrite_operator_custom_prompts() {
        let mut config = AgentConfig::default();
        config.character_name = "Iris".into();
        config.character_description = "Old character voice.".into();
        config.system_prompt = config.legacy_character_prompt();
        config.normalize_character_prompt();
        assert_eq!(config.system_prompt, default_system_prompt());
        config.character_name.clear();
        config.character_description.clear();
        assert!(!config.identity_context().contains("Old character voice."));
        config.system_prompt = "The operator's custom instructions.".into();
        config.normalize_character_prompt();
        assert_eq!(config.system_prompt, "The operator's custom instructions.");
    }

    #[test]
    fn identity_compiles_character_fields_without_ui_rebuild_and_preserves_custom_policy() {
        let mut config = AgentConfig::default();
        config.character_name = "Iris".into();
        config.operator_name = "Morgan".into();
        config.character_description = "{{char}} repairs lamps with {{user}}.".into();
        config.character_personality = "Patient and precise.".into();
        config.character_scenario = "At the Cobalt lighthouse.".into();
        config.character_example_dialogue = "{{Char}}: The light is steady, {{User}}.".into();
        config.character_system_prompt = "Use short sentences.".into();
        config.system_prompt = "Keep the operator's custom policy.".into();
        let identity = config.identity_context();
        for text in [
            "Agent name: Iris",
            "Iris repairs lamps with Morgan.",
            "Patient and precise.",
            "At the Cobalt lighthouse.",
            "Iris: The light is steady, Morgan.",
            "Use short sentences.",
            "Keep the operator's custom policy.",
        ] {
            assert!(identity.contains(text), "missing {text}");
        }
        config.system_prompt = config.legacy_character_prompt();
        assert_eq!(
            config
                .identity_context()
                .matches("Patient and precise.")
                .count(),
            1
        );
    }

    #[test]
    fn living_loop_is_alive_by_default_without_enabling_private_sensors() {
        let config = AgentConfig::default();
        assert!(config.enable_ambient_loop);
        assert!(config.enable_journal);
        assert!(config.enable_concerns);
        assert!(config.enable_dream_cycle);
        assert!(!config.loose_mode);
        assert_eq!(config.loose_max_consecutive_episodes, 8);
        assert!(!config.enable_screen_capture_in_loop);
        assert!(!config.enable_camera_capture_tool);
        assert!(!config.enable_self_reflection);
    }

    #[test]
    fn missing_living_loop_fields_deserialize_to_alive_defaults() {
        let config: AgentConfig = toml::from_str("").expect("empty config uses serde defaults");
        let defaults = AgentConfig::default();
        assert!(config.enable_ambient_loop);
        assert!(config.enable_journal);
        assert!(config.enable_concerns);
        assert!(config.enable_dream_cycle);
        assert!(!config.loose_mode);
        assert_eq!(config.disable_chat_turn_limit, defaults.disable_chat_turn_limit);
        assert_eq!(
            config.disable_background_subtask_turn_limit,
            defaults.disable_background_subtask_turn_limit
        );
        assert_eq!(config.guiding_principles, defaults.guiding_principles);
        assert_eq!(config.max_posts_per_hour, defaults.max_posts_per_hour);
        assert_eq!(config.chat_max_tokens, defaults.chat_max_tokens);
        assert_eq!(config.orientation_timeout_secs, defaults.orientation_timeout_secs);
    }

    #[test]
    fn appearance_is_backward_compatible_and_round_trips() {
        let mut config: AgentConfig = toml::from_str("").unwrap();
        assert_eq!(config.appearance, AppearanceConfig::default());
        let partial: AgentConfig = toml::from_str("[appearance]\ndark = false").unwrap();
        assert_eq!(
            partial.appearance.base_color,
            AppearanceConfig::default().base_color
        );
        assert!(!partial.appearance.dark);
        config.appearance.base_color = [140, 110, 220];
        config.appearance.dark = false;
        let restored: AgentConfig = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(restored.appearance, config.appearance);
        let json: AgentConfig =
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
        assert_eq!(json.appearance, config.appearance);
    }
}
