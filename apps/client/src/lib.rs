//! HyperPlayer client core: API access, progressive streaming, adaptive quality
//! and the decode pipeline. The binary (`main.rs`) adds the Slint UI on top.

pub mod adaptive;
pub mod api;
pub mod credentials;
pub mod dirs;
pub mod dsp;
pub mod engine;
pub mod eq;
pub mod exclusive;
pub mod i18n;
pub mod palette;
pub mod pipeline;
pub mod playback;
pub mod player;
pub mod replaygain;
pub mod roles;
pub mod settings;
pub mod spectrum;
pub mod stream;
pub mod trust;
