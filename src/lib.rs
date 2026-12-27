//! Instant file name search for NTFS drives.

// This library only exists to be shared by the programs.
#![allow(clippy::missing_safety_doc, clippy::len_without_is_empty, clippy::type_complexity)]

#[cfg(not(all(windows, target_arch = "x86_64")))]
compile_error!("issai only supports 64-bit Windows on x86");

pub mod admin;
pub mod appdata;
pub mod bits;
pub mod cli;
pub mod column;
pub mod com;
pub mod engine;
pub mod fold;
pub mod folders;
pub mod guard;
pub mod gui;
pub mod history;
pub mod index;
pub mod journal;
pub mod json;
pub mod mapped;
pub mod mcp;
pub mod names;
pub mod ntfs;
pub mod paths;
pub mod performance;
pub mod pipe;
pub mod policy;
pub mod processes;
pub mod query;
pub mod regex;
pub mod registry;
pub mod reserve;
pub mod results;
pub mod scan;
pub mod scripts;
pub mod search;
pub mod selftest;
pub mod service;
pub mod setup;
pub mod shortcut;
pub mod space;
pub mod startup;
pub mod state;
pub mod store;
pub mod update;
pub mod verify;
pub mod volume;
pub mod walk;
