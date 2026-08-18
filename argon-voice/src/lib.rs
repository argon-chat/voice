//! `argon-voice` — a deliberately small C-ABI facade over the LiveKit Rust SDK.
//!
//! # Scope
//!
//! This carries audio, reports how well it is carrying it, and reports who is
//! making noise. It does **not** expose participants, tracks, publications,
//! metadata, data channels, video, or anything else LiveKit offers. Room
//! membership, mute flags and streaming flags belong to the Argon server's event
//! stream and live in the app's own store; duplicating them here would create two
//! sources of truth for the same facts.
//!
//! # Why not `livekit-ffi`
//!
//! `livekit-ffi` is the protobuf-over-FFI layer LiveKit ships for its own
//! bindings. It brings a global callback dispatcher, its own handle registry and a
//! protobuf schema an order of magnitude larger than this interface, and it has
//! already been tried in this app and crashed the host process. This crate depends
//! on the `livekit` crate directly instead: ~600 lines of Rust against a public
//! Rust API, with one owner thread and no global state beyond libwebrtc's own.
//!
//! # Layout
//!
//! * [`ffi`] — every `extern "C"` symbol, the threading contract and the string
//!   ownership rules. Read this first.
//! * [`engine`] — the actor that owns the `livekit::Room` and the roster mirror.
//! * [`audio`] — capture queue and playout mixer. The microphone and the speaker
//!   belong to the caller; this is where their samples cross over.
//! * [`roster`] — the plain-data room model the snapshot reads.
//! * [`snapshot`] — string arenas and the owned snapshot allocation.
//! * [`platform`] — Android JavaVM/Context bootstrap for libwebrtc.

mod audio;
mod engine;
pub mod ffi;
mod logging;
mod platform;
mod roster;
mod snapshot;

pub use ffi::*;
