use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

pub struct AppConfig {
    pub bind_address: SocketAddr,
    pub database_url: String,
    /// Same URL as `database_url` but with the password replaced by `****`, safe for logs.
    pub database_url_safe: String,
    /// Allowed CORS origins (comma-separated via `CORS_ALLOWED_ORIGINS`). Empty means all origins are allowed.
    pub cors_allowed_origins: Vec<String>,
    /// Maximum request body size in bytes (default: 1 MiB, configurable via `MAX_BODY_SIZE`).
    pub max_body_size: usize,
    /// Optional bootstrap admin user name and token. When token is set, the user and token are ensured at startup.
    pub admin_bootstrap_name: String,
    pub admin_bootstrap_token: Option<String>,
    /// Path to the operator-provided AI DJ on-device model file (`.task`), set via `DJ_MODEL_PATH`.
    /// The server never bundles or downloads this itself - the operator places their own
    /// license-accepted, converted model file at this path.
    pub dj_model_path: Option<PathBuf>,
    /// Version label for the configured DJ model, set via `DJ_MODEL_VERSION` (used by clients for cache-busting).
    pub dj_model_version: String,
    /// Optional operator-owned JSON script-model catalog, set with `DJ_MODELS_MANIFEST_PATH`.
    /// When set, it replaces the single `DJ_MODEL_PATH` model.
    pub dj_models_manifest_path: Option<PathBuf>,
    /// Path to the operator-provided AI DJ neural voice bundle (a zip containing a Piper/VITS
    /// `.onnx` model + `tokens.txt`), set via `DJ_VOICE_MODEL_PATH`.
    pub dj_voice_model_path: Option<PathBuf>,
    /// Version label for the configured DJ voice model, set via `DJ_VOICE_MODEL_VERSION`.
    pub dj_voice_model_version: String,
    /// Optional operator-owned JSON catalog manifest, set with `DJ_VOICE_MODELS_MANIFEST_PATH`.
    pub dj_voice_models_manifest_path: Option<PathBuf>,
    pub dj_intros: crate::dj_intros::IntroConfig,
    /// Directory with multilingual-e5-small `config.json`, `tokenizer.json`, `model.safetensors`
    /// (`DJ_EMBEDDING_MODEL_DIR`). Unset or unloadable disables passage retrieval and ingestion.
    #[allow(dead_code)]
    pub dj_embedding_model_dir: Option<PathBuf>,
    /// Genius API client access token (`GENIUS_TOKEN`); unset skips the Genius source.
    #[allow(dead_code)]
    pub genius_token: Option<String>,
    /// Last.fm API key (`LASTFM_API_KEY`); unset skips the Last.fm source.
    #[allow(dead_code)]
    pub lastfm_api_key: Option<String>,
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let bind_address =
            std::env::var("BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1:8080".into());
        let db_host = std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let db_port = std::env::var("DB_PORT").unwrap_or_else(|_| "5432".into());
        let db_user = std::env::var("DB_USER").unwrap_or_else(|_| "postgres".into());
        let db_password = std::env::var("DB_PASSWORD")
            .with_context(|| "DB_PASSWORD environment variable is required but not set")?;
        let db_name = std::env::var("DB_NAME").unwrap_or_else(|_| "any_player_sync".into());
        let db_sslmode = std::env::var("DB_SSLMODE").unwrap_or_else(|_| "prefer".into());

        // DB_USER/DB_PASSWORD can contain characters (`@`, `#`, `:`, ...) that are
        // structurally significant in a URL - unescaped, they silently corrupt the
        // parsed host/port (e.g. `#` truncates everything after it as a URL fragment).
        let db_user_encoded = utf8_percent_encode(&db_user, NON_ALPHANUMERIC).to_string();
        let db_password_encoded = utf8_percent_encode(&db_password, NON_ALPHANUMERIC).to_string();

        let database_url = format!(
            "postgres://{db_user_encoded}:{db_password_encoded}@{db_host}:{db_port}/{db_name}?sslmode={db_sslmode}"
        );
        let database_url_safe = format!(
            "postgres://{db_user_encoded}:****@{db_host}:{db_port}/{db_name}?sslmode={db_sslmode}"
        );

        let cors_allowed_origins = std::env::var("CORS_ALLOWED_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();

        let max_body_size = std::env::var("MAX_BODY_SIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1024 * 1024); // 1 MiB default

        let admin_bootstrap_name = std::env::var("ADMIN_BOOTSTRAP_NAME")
            .unwrap_or_else(|_| "admin".to_string())
            .trim()
            .to_string();

        let admin_bootstrap_token = std::env::var("ADMIN_BOOTSTRAP_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        let bind_address = bind_address
            .parse()
            .with_context(|| format!("invalid BIND_ADDRESS '{bind_address}'"))?;

        let dj_model_path = std::env::var("DJ_MODEL_PATH")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let dj_model_version =
            std::env::var("DJ_MODEL_VERSION").unwrap_or_else(|_| "unversioned".to_string());

        let dj_models_manifest_path = std::env::var("DJ_MODELS_MANIFEST_PATH")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let dj_voice_model_path = std::env::var("DJ_VOICE_MODEL_PATH")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let dj_voice_model_version =
            std::env::var("DJ_VOICE_MODEL_VERSION").unwrap_or_else(|_| "unversioned".to_string());

        let dj_voice_models_manifest_path = std::env::var("DJ_VOICE_MODELS_MANIFEST_PATH")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let optional = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let dj_embedding_model_dir = optional("DJ_EMBEDDING_MODEL_DIR").map(PathBuf::from);
        let genius_token = optional("GENIUS_TOKEN");
        let lastfm_api_key = optional("LASTFM_API_KEY");

        Ok(Self {
            bind_address,
            database_url,
            database_url_safe,
            cors_allowed_origins,
            max_body_size,
            admin_bootstrap_name,
            admin_bootstrap_token,
            dj_model_path,
            dj_model_version,
            dj_models_manifest_path,
            dj_voice_model_path,
            dj_voice_model_version,
            dj_voice_models_manifest_path,
            dj_intros: crate::dj_intros::IntroConfig {
                vocals: optional("DJ_SPLEETER_VOCALS_MODEL").map(PathBuf::from),
                accompaniment: optional("DJ_SPLEETER_ACCOMPANIMENT_MODEL").map(PathBuf::from),
            },
            dj_embedding_model_dir,
            genius_token,
            lastfm_api_key,
        })
    }
}
