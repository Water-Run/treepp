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

/// Command-line argument parsing.
pub mod cli;
/// Configuration types and validation.
pub mod config;
/// Error types shared across modules.
pub mod error;
/// Output serialization and writing.
pub mod output;
/// Tree rendering.
pub mod render;
/// Filesystem scanning.
pub mod scan;
