//! # UI – Zed UI Primitives & Components
//!
//! This crate provides a set of UI primitives and components that are used to build all of the elements in Zed's UI.
//!
//! ## Related Crates:
//!
//! - [`zed_macros`] - proc_macros support for this crate
//! - `ui_input` - the single line input component

pub mod assets;
pub mod component;
pub mod menu;
pub mod ui_input;
extern crate self as ui;
pub mod component_prelude;
mod components;
pub mod prelude;
mod styles;
mod traits;
pub mod utils;

pub use components::*;
pub use prelude::*;
pub use styles::*;
pub use traits::animation_ext::*;
