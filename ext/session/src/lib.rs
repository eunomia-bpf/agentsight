// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! Portable session IR, parsers, discovery, and process matching for local AI
//! coding-agent transcripts.
//!
//! The crate currently normalizes Claude Code, Codex, Gemini CLI, Cursor,
//! Antigravity, and CodeBuddy CLI sessions.
//! It intentionally stops at session data and process/session correlation; UI,
//! database storage, eBPF collection, and OpenTelemetry export belong in
//! extensions that consume this crate.

#[cfg(target_arch = "wasm32")]
mod component;
mod parser;
mod process_match;
mod types;

pub const AGENT_CLAUDE: &str = "claude";
pub const AGENT_CODEX: &str = "codex";
pub const AGENT_GEMINI: &str = "gemini";
pub const AGENT_CURSOR: &str = "cursor";
pub const AGENT_CODEBUDDY: &str = "codebuddy";
pub const AGENT_ANTIGRAVITY: &str = "antigravity";

pub const TRACE_EBPF_FILE: &str = "ebpf_file";
pub const TRACE_PROC_FD: &str = "proc_fd";
pub const TRACE_STICKY_BINDING: &str = "sticky";
pub const TRACE_RECENT_CWD: &str = "cwd_recent";
pub const SOURCE_SESSION_PROCESS_MATCH: &str = "agent_session.process_match";

pub use types::{
    AgentSession, LlmResponse, PlanStep, SessionCache, SessionCandidate, SessionDirStat,
    SessionEvents, TokenUsage, ToolEvent, ToolPath, UserPrompt,
};

pub use parser::{
    agent_source_for_path, codex_exec_prompt, codex_latest_plan, codex_total_token_usage,
    collapse_project_path, command_process_chain, contains_private_marker, count_session_dirs,
    count_session_dirs_in_home, discover_session_files, discover_session_files_in_dir,
    discover_session_files_in_home, fixture_session_path, is_codex_cli_entrypoint,
    normalize_session_log_path, parse_session_content, parse_session_file, parse_session_path,
    path_component_strings, path_group, refresh_session_candidate, semantic_task_label,
    session_candidate_from_path, session_log_path_from_str, short_hash, tool_category,
    truncate_clean,
};

pub use process_match::{
    LiveProcessCandidate, ProcessKey, ProcessTree, SessionProcessInput, SessionProcessMatch,
    SessionProcessMatcher, SessionProcessMatches,
};
