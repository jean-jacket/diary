//! A local-first, encrypted diary. The binary (`src/main.rs`) is a thin CLI
//! wrapper around this library so that all core behaviour is testable without
//! a terminal.

// Style preferences: nested `if let` and explicit comparators read more clearly here.
#![allow(clippy::collapsible_if, clippy::type_complexity, clippy::unnecessary_sort_by, clippy::manual_checked_ops)]

pub mod crypto;
pub mod entry;
pub mod storage;
pub mod vault;
pub mod search;
pub mod editor;
pub mod export;
pub mod import;
pub mod insights;
pub mod session;
pub mod settings;
pub mod cli;
