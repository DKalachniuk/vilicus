//! Variables the helper may have inherited that must not reach the programs it starts.
//!
//! A helper started from inside Claude Code inherits that session's markers — the variables a
//! running `claude` sets for its own child processes (`CLAUDECODE`, `CLAUDE_PID`, the session id,
//! the child-session and messaging channel, the IDE port). A `claude` that sees them behaves as
//! the child of a session that is long gone, so they are removed. Claude Code's *settings*
//! (`CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CODE_GIT_BASH_PATH`, …) are
//! left alone: the user configured them and agents need them. `VILICUS_TOKEN` and
//! `VILICUS_DETACHED` are the helper's own settings.

use std::ffi::OsString;

/// Exact names of the inherited session markers and the helper's own variables.
const NAMES: [&str; 15] = [
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SSE_PORT",
    "VILICUS_DETACHED",
    "VILICUS_DIAGNOSTICS",
    "VILICUS_TOKEN",
    // The hook channel of a Claude session (`hook`): the session's id, the pipe and the spool
    // folder belong to that session only.
    "VILICUS_SESSION",
    "VILICUS_MCP_KEY",
    "VILICUS_PROVIDER",
    "VILICUS_CODEX_SHELL",
    "VILICUS_HOOKS",
    "VILICUS_SPOOL",
];

/// Prefixes of per-session marker families (child-session data, the parent's messaging channel).
const PREFIXES: [&str; 2] = ["CLAUDE_CODE_CHILD_", "CLAUDE_CODE_MESSAGING_"];

/// Whether `name` is one of those variables. Windows variable names ignore case.
pub fn is_private(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    NAMES.contains(&name.as_str()) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The names of those variables in this process's environment.
pub fn private_vars() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_str().is_some_and(is_private))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_markers_and_helper_variables_are_private() {
        for name in [
            "CLAUDECODE",
            "ClaudeCode",
            "CLAUDE_PID",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_SESSION_ATTENDED",
            "CLAUDE_CODE_SSE_PORT",
            "claude_code_child_session",
            "CLAUDE_CODE_CHILD_NOTES_DIR",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "VILICUS_TOKEN",
            "VILICUS_DETACHED",
            "VILICUS_SESSION",
            "VILICUS_HOOKS",
            "VILICUS_MCP_KEY",
            "VILICUS_PROVIDER",
            "VILICUS_CODEX_SHELL",
            "vilicus_spool",
        ] {
            assert!(is_private(name), "{name}");
        }
    }

    #[test]
    fn claude_code_settings_and_ordinary_variables_pass_through() {
        for name in [
            "PATH",
            "NO_COLOR",
            "CLAUDE",
            "CLAUDE_CODE",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_GIT_BASH_PATH",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "CLAUDE_CODE_ENABLE_TELEMETRY",
            "CLAUDE_CODE_SESSION_TIMEOUT_SETTING",
            "VILICUS_OTHER",
        ] {
            assert!(!is_private(name), "{name}");
        }
    }
}
