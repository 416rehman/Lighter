//! Lighter's desktop slab: a GPU-rendered, borderless window with no webview.
//!
//! Layers, bottom up:
//! - [`theme`], [`motion`], [`layout`], [`cells`]: tokens, springs, spatial math, packed cells.
//! - [`backend`]: the narrow trait between the slab and the engine; [`engine`] implements it
//!   over `lighter_core` ([`backend::NoBackend`] stands in for headless tests).
//! - [`text`], [`preview`], [`scene`]: shaping and glyph atlas, tile previews, instanced
//!   primitives.
//! - [`render`]: wgpu pipelines (`shaders/*.wgsl`), offscreen capture, GPU timing.
//! - [`ui`]: the state machine (IDLE, DRAG_OVER, tiles, MICRO_MOSAIC, GROUPED), input, focus,
//!   accessibility tree. Independent of winit so tests drive it headlessly.
//! - [`app`]: winit event loop, surface, pacing; [`platform`]: OS specifics; [`instance`]: one
//!   app per user, serving files opened from other processes.
//!
//! See `docs/UI_INTERNALS.md` for the architecture and performance notes.

pub mod app;
pub mod backend;
pub mod cells;
pub mod dragprobe;
pub mod engine;
pub mod instance;
pub mod layout;
mod measured;
pub mod motion;
pub mod platform;
pub mod preview;
pub mod raster;
pub mod render;
pub mod renderer_state;
pub mod scene;
pub mod text;
pub mod theme;
pub mod trim_media;
pub mod ui;
