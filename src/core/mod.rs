//! Core installer engine and shared state, independent of any frontend.

pub mod archive;
pub mod board;
pub mod bundle;
pub mod catalog;
pub mod connectivity;
pub mod controller;
pub mod disk;
pub mod fetch;
pub mod install;
pub mod layout;
pub mod mcu;
pub mod menu;
pub mod metadata;
pub mod model;
pub mod power;
pub mod provision;
pub mod removable;
pub mod stage;
pub mod storage;
pub mod ufs;

pub use controller::{Config, Controller};
