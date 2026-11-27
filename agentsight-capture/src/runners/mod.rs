// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

use crate::event::Event;
use async_trait::async_trait;
use futures::stream::Stream;
use std::pin::Pin;

pub type EventStream = Pin<Box<dyn Stream<Item = Event> + Send>>;
pub type RunnerError = Box<dyn std::error::Error + Send + Sync>;

#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&mut self) -> Result<EventStream, RunnerError>;

    fn add_analyzer(self, analyzer: Box<dyn crate::analyzers::Analyzer>) -> Self
    where
        Self: Sized;
}

pub mod agent;
#[cfg(any(test, windows))]
pub(crate) mod bounded_map;
pub mod common;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod lima;
pub mod process;
#[cfg(windows)]
pub mod windows_etw;

pub use agent::AgentRunner;
pub use common::BinaryRunner;
#[cfg(any(test, feature = "test-support"))]
pub use fake::FakeRunner;
pub use lima::{LimaConfig, LimaRunner};
pub use process::ProcessRunner;
#[cfg(windows)]
pub use windows_etw::{
    WindowsEtwProcessRunner, WindowsEtwSessionKind, current_process_token_is_elevated,
};
