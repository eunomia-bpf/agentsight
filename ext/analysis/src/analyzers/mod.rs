// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

pub use agentsight_capture_core::analyzers::{Analyzer, AnalyzerError};

pub mod auth_header_remover;
mod capture_metadata;
pub mod common;
mod connection_registry;
pub mod content_redactor;
mod filter_base;
mod filter_metrics;
pub mod http_decompressor;
pub mod http_filter;
pub mod http_parser;
pub mod materializing;
pub mod mcp_stdio;
mod protocol_events;
pub mod sse_processor;
pub mod ssl_filter;
pub mod timestamp_normalizer;

#[cfg(test)]
mod sse_processor_tests;

pub use auth_header_remover::AuthHeaderRemover;
pub use content_redactor::{
    ContentRedactor, RedactionMode, RedactionRule, RedactionStats, redact_json_value, redact_text,
};
pub use http_decompressor::HTTPDecompressor;
pub use http_filter::{HTTPFilter, print_global_http_filter_metrics};
pub use http_parser::HTTPParser;
pub use materializing::MaterializingAnalyzer;
pub use mcp_stdio::McpStdioAnalyzer;
pub use sse_processor::SSEProcessor;
pub use ssl_filter::{SSLFilter, print_global_ssl_filter_metrics};
pub use timestamp_normalizer::TimestampNormalizer;

#[cfg(test)]
#[path = "mod_tests.rs"]
mod comprehensive_analyzer_chain_tests;
