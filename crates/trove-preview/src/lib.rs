//! What a file is and what stands for it: the facts the previews list, and the freedesktop
//! thumbnail cache.

mod config;
mod engine;
mod facts;
mod info;
mod mime;
mod size;
mod text;
pub mod thumbs;

pub use config::Config;
pub use engine::Engine;
pub use facts::{Facts, Want, facts};
pub use info::{Access, Info, info, info_blocking};
pub use thumbs::{Made, ThumbSize, Thumbnails};
