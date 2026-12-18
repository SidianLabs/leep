use leep_cli::cache::Cache;

/// Everything the server needs, normally read from the environment.
#[derive(Clone, Default)]
pub struct Config {
    pub server: String,
    pub token: Option<String>,
    pub author: String,
    /// Defaults recorded as `agent.*` on every commit; tool arguments win.
    pub agent_model: Option<String>,
    pub agent_session: Option<String>,
    pub agent_prompt: Option<String>,
    pub agent_tests: Option<String>,
    /// Blob cache shared with the `leep` CLI; `None` disables caching.
    pub cache: Option<Cache>,
}

/// By hand, so a `{:?}` of the config never prints the token.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("server", &leep_core::redact::url(&self.server))
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("author", &self.author)
            .field("agent_model", &self.agent_model)
            .field("agent_session", &self.agent_session)
            .field("agent_prompt", &self.agent_prompt)
            .field("agent_tests", &self.agent_tests)
            .field("cache", &self.cache.is_some())
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let server = var("LEEP_SERVER")
            .ok_or("LEEP_SERVER is not set (for example http://127.0.0.1:7070)")?;
        // Without LEEP_TOKEN, the login `leep auth login` stored for this
        // user (ADR 0116), so an MCP config never has to hold a secret.
        let token = var("LEEP_TOKEN").or_else(|| leep_cli::commands::auth::stored_token(&server));
        Ok(Config {
            server,
            token,
            author: var("LEEP_AUTHOR")
                .or_else(|| var("USER"))
                .unwrap_or_else(|| "agent".into()),
            agent_model: var("LEEP_AGENT_MODEL"),
            agent_session: var("LEEP_AGENT_SESSION"),
            agent_prompt: var("LEEP_AGENT_PROMPT"),
            agent_tests: var("LEEP_AGENT_TESTS"),
            cache: Cache::from_env().ok(),
        })
    }
}
