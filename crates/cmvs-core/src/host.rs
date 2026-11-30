//! Host capability traits and adapters for filesystem, resources, audio, video, input, gestures, and settings.

pub mod audio;
pub mod filesystem;
pub mod gesture;
pub mod image;
pub mod input;
pub mod movie;
pub mod platform;
pub mod random;
pub mod resources;
pub mod settings;
pub mod text_encoding;

pub use text_encoding::TextEncoding;
