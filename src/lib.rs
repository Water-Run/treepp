//! Library entry point for tree++.
//!
//! This crate exposes the same modules used by the command-line binary so
//! documentation examples and integration code can refer to `treepp::...`.
//!
//! File: src/lib.rs
//! Author: WaterRun
//! Date: 2026-06-03

#![forbid(unsafe_code)]
#![deny(warnings)]
#![deny(missing_docs)]
#![allow(dead_code)]

#[cfg(not(windows))]
compile_error!("treepp supports Windows only");

/// Application orchestration and injectable process environment.
#[cfg(windows)]
pub mod app;
/// Command-line argument parsing.
#[cfg(windows)]
pub mod cli;
/// Configuration types and validation.
#[cfg(windows)]
pub mod config;
/// Error types shared across modules.
#[cfg(windows)]
pub mod error;
/// Output serialization and writing.
#[cfg(windows)]
pub mod output;
/// Tree rendering.
#[cfg(windows)]
pub mod render;
/// Filesystem scanning.
#[cfg(windows)]
pub mod scan;
