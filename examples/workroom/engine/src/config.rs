//! Network settings expected by the wrev auth and Responses modules.
use anyhow::Result;
use std::time::Duration;

pub fn auth_timeout() -> Result<Duration> {
    Ok(Duration::from_secs(30))
}

pub fn model_timeout() -> Result<Duration> {
    Ok(Duration::from_secs(180))
}

pub fn prompt_cache_retention() -> Result<Option<String>> {
    Ok(None)
}

pub struct OAuthCallbackConfig {
    pub timeout: Duration,
    pub read_timeout: Duration,
}

impl OAuthCallbackConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            timeout: Duration::from_secs(300),
            read_timeout: Duration::from_secs(2),
        })
    }
}
