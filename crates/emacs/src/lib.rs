//! Shared Emacs-style editor core for the `rust_emacs` programs.
//!
//! The modules here are program-agnostic: buffers, key translation, the kill
//! ring, input history, and incremental-search state.

pub mod arg;
pub mod backend;
pub mod buffer;
pub mod clipboard;
pub mod config;
pub mod edit;
pub mod input;
pub mod isearch;
pub mod keymap;
pub mod kill;
pub mod killring;
pub mod kmacro;
pub mod paste;
pub mod prefix;
pub mod prompt;
pub mod registry;
pub mod search;
pub mod spell;
pub mod state;
pub mod terminal;
pub mod text;
pub mod theme;
pub mod ui;
pub mod window;
