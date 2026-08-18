//! The entire C ABI of `argon-voice`.
//!
//! Everything csbindgen turns into C# lives in this file. Rules for anything added here:
//!
//! * `#[no_mangle] pub unsafe extern "C" fn` only, primitive / `#[repr(C)]` types only.
//! * Every entry point wraps its body in [`guard`] so a Rust panic becomes
//!   [`ARGON_VOICE_ERR_PANIC`] instead of unwinding into the CLR (which is UB and
//!   would take the app down).
//! * Nothing blocks. Every mutating call posts a message to the engine actor and
//!   returns. That is what makes it safe to call these from the UI thread while
//!   callbacks are being raised from tokio worker threads. The one read call,
//!   [`argon_voice_snapshot`], takes a short read lock on a plain-data mirror and
//!   never touches the LiveKit SDK.
//!
//! # Threading contract (this is the part the C# side must respect)
//!
//! * The three callbacks registered in [`argon_voice_create`] are invoked on **tokio
//!   worker threads owned by this library**, never on the thread that called into it.
//!   They may fire concurrently with any other `argon_voice_*` call.
//!   They must not block, must not call back into `argon_voice_*`, and must not
//!   touch UI. Copy the payload, hand it to a queue, return.
//! * All `argon_voice_*` functions are safe to call from any thread, and safe to
//!   call concurrently on the same handle.
//! * [`argon_voice_destroy`] is the one exception: it joins the engine thread and
//!   guarantees that no callback is running or will run once it returns. Do not
//!   call it from inside a callback (self-join deadlock).
//!
//! # String ownership
//!
//! Exactly two rules, and they never overlap:
//!
//! **A — anything reached from a callback argument is borrowed.** Every
//! `*const c_char` inside [`ArgonVoiceLevel`], [`ArgonVoiceParticipant`],
//! [`ArgonVoiceTrack`] and [`ArgonVoiceRoomEvent`], and the arrays themselves, are
//! valid *only for the duration of that callback invocation*. Copy what you need
//! before returning. Do not free them.
//!
//! **B — a snapshot is owned by the library and freed by one explicit call.**
//! [`argon_voice_snapshot`] returns a single allocation; every array and every
//! string reachable from it stays valid until [`argon_voice_snapshot_free`] is
//! called with that exact pointer, exactly once. Never free anything inside it
//! individually, and never mix it with rule A.
//!
//! Caller-sized buffers were considered and rejected for the snapshot: its shape is
//! N participants × M tracks × K strings, so a fill-my-buffer API would need either
//! a two-pass size query or a serialisation format, both of which have more ways to
//! be got subtly wrong than "one pointer, one free".

use std::ffi::{c_char, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

use crate::engine::{Command, Engine};
use crate::snapshot::SnapshotBox;

// ---------------------------------------------------------------------------
// Result codes
// ---------------------------------------------------------------------------

/// Call accepted. Note that this only means "queued": connection failures are
/// reported asynchronously through the status callback, not through this code.
pub const ARGON_VOICE_OK: i32 = 0;
/// A null or otherwise unusable handle was passed.
pub const ARGON_VOICE_ERR_HANDLE: i32 = -1;
/// A null pointer or non-UTF-8 string was passed.
pub const ARGON_VOICE_ERR_ARG: i32 = -2;
/// A Rust panic was caught at the boundary. The handle should be considered
/// poisoned; destroy it and create a new one.
pub const ARGON_VOICE_ERR_PANIC: i32 = -3;
/// The engine could not be started (tokio runtime creation failed).
pub const ARGON_VOICE_ERR_RUNTIME: i32 = -4;
/// The engine actor has already shut down; the handle is dead.
pub const ARGON_VOICE_ERR_CLOSED: i32 = -5;
/// Android-only: libwebrtc could not be bound to the JavaVM / Context.
pub const ARGON_VOICE_ERR_PLATFORM: i32 = -6;

// ---------------------------------------------------------------------------
// Connection state — mirrors Argon.Mobile.Services.VoiceConnection
// ---------------------------------------------------------------------------

pub const ARGON_VOICE_STATE_DISCONNECTED: i32 = 0;
pub const ARGON_VOICE_STATE_CONNECTING: i32 = 1;
pub const ARGON_VOICE_STATE_CONNECTED: i32 = 2;
pub const ARGON_VOICE_STATE_RECONNECTING: i32 = 3;
pub const ARGON_VOICE_STATE_FAILED: i32 = 4;

/// Sentinel used for `rtt_ms` while the round-trip time is not known yet.
pub const ARGON_VOICE_RTT_UNKNOWN: i32 = -1;

// ---------------------------------------------------------------------------
// Room model enumerations
// ---------------------------------------------------------------------------

/// Ordered worst-to-best so `>=` comparisons work on the C# side.
pub const ARGON_VOICE_QUALITY_LOST: i32 = 0;
pub const ARGON_VOICE_QUALITY_POOR: i32 = 1;
pub const ARGON_VOICE_QUALITY_GOOD: i32 = 2;
pub const ARGON_VOICE_QUALITY_EXCELLENT: i32 = 3;

pub const ARGON_VOICE_TRACK_KIND_UNKNOWN: i32 = 0;
pub const ARGON_VOICE_TRACK_KIND_AUDIO: i32 = 1;
pub const ARGON_VOICE_TRACK_KIND_VIDEO: i32 = 2;

/// LiveKit models "screenshare" as a track *source*, not a kind — a screenshare is
/// a video track whose source is `SCREENSHARE`, and its audio is a separate audio
/// track with source `SCREENSHARE_AUDIO`. Both are reported, so the consumer can
/// treat (kind, source) as the full classification.
pub const ARGON_VOICE_SOURCE_UNKNOWN: i32 = 0;
pub const ARGON_VOICE_SOURCE_CAMERA: i32 = 1;
pub const ARGON_VOICE_SOURCE_MICROPHONE: i32 = 2;
pub const ARGON_VOICE_SOURCE_SCREENSHARE: i32 = 3;
pub const ARGON_VOICE_SOURCE_SCREENSHARE_AUDIO: i32 = 4;

// ---------------------------------------------------------------------------
// Room event kinds
// ---------------------------------------------------------------------------

/// The roster was emptied: a disconnect, or the start of a fresh session. Drop
/// everything you have; `PARTICIPANT_JOINED`/`TRACK_PUBLISHED` events for the new
/// session follow immediately after.
pub const ARGON_VOICE_EVENT_ROOM_RESET: i32 = 0;
pub const ARGON_VOICE_EVENT_PARTICIPANT_JOINED: i32 = 1;
pub const ARGON_VOICE_EVENT_PARTICIPANT_LEFT: i32 = 2;
/// Name, metadata, attributes or permissions changed.
pub const ARGON_VOICE_EVENT_PARTICIPANT_UPDATED: i32 = 3;
/// Speaking, aggregate mute or connection quality changed.
pub const ARGON_VOICE_EVENT_PARTICIPANT_STATE: i32 = 4;
pub const ARGON_VOICE_EVENT_TRACK_PUBLISHED: i32 = 5;
pub const ARGON_VOICE_EVENT_TRACK_UNPUBLISHED: i32 = 6;
pub const ARGON_VOICE_EVENT_TRACK_SUBSCRIBED: i32 = 7;
pub const ARGON_VOICE_EVENT_TRACK_UNSUBSCRIBED: i32 = 8;
pub const ARGON_VOICE_EVENT_TRACK_MUTED: i32 = 9;
pub const ARGON_VOICE_EVENT_TRACK_UNMUTED: i32 = 10;

// ---------------------------------------------------------------------------
// Payload structs
// ---------------------------------------------------------------------------

/// One speaking level.
///
/// `identity` is the LiveKit participant identity as a NUL-terminated UTF-8 string.
/// The server issues the join token, so by convention it is the user id in the
/// canonical 36-character `Guid` form. This library never interprets it — it is
/// passed through verbatim.
///
/// String ownership: rule A (borrowed for the callback only).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArgonVoiceLevel {
    pub identity: *const c_char,
    /// 0.0 ..= 1.0, as the SFU's mixer reported it.
    pub level: f32,
}

/// A participant as LiveKit sees it.
///
/// All four strings are always non-null; absent values are the empty string.
/// `identity` is verbatim — it is **not** forced through `Guid`, because agents,
/// SIP callers and egress workers legitimately have non-Guid identities and the
/// caller may want to see them.
///
/// String ownership: rule A inside a callback, rule B inside a snapshot.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArgonVoiceParticipant {
    pub identity: *const c_char,
    pub sid: *const c_char,
    pub name: *const c_char,
    pub metadata: *const c_char,
    pub is_local: bool,
    pub is_speaking: bool,
    /// True when nothing this participant publishes can currently be heard: every
    /// audio publication is muted, or there is none. Aggregated from the track list
    /// because LiveKit has no participant-level mute.
    pub is_muted: bool,
    /// One of the `ARGON_VOICE_QUALITY_*` constants.
    pub connection_quality: i32,
    /// Last level seen for this participant, 0.0 ..= 1.0. The levels callback is
    /// the low-latency path; this is a convenience for snapshots.
    pub audio_level: f32,
}

/// A track publication as LiveKit sees it.
///
/// String ownership: rule A inside a callback, rule B inside a snapshot.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArgonVoiceTrack {
    pub sid: *const c_char,
    pub name: *const c_char,
    /// Identity of the publisher. Set on every track, including inside events, so
    /// the flat snapshot array needs no nesting.
    pub owner_identity: *const c_char,
    /// One of the `ARGON_VOICE_TRACK_KIND_*` constants.
    pub kind: i32,
    /// One of the `ARGON_VOICE_SOURCE_*` constants.
    pub source: i32,
    pub muted: bool,
    /// Remote tracks: whether we are currently receiving it. Always true for local
    /// tracks, where the question does not apply.
    pub subscribed: bool,
    pub is_local: bool,
}

/// One delta on the room model.
///
/// Flat rather than a union: `kind` says which fields matter, `has_track` says
/// whether `track` is populated. `participant` is always populated — every event
/// this ABI raises belongs to someone.
///
/// String ownership: rule A. The event, and everything reachable from it, dies when
/// the callback returns.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArgonVoiceRoomEvent {
    /// One of the `ARGON_VOICE_EVENT_*` constants.
    pub kind: i32,
    pub participant: ArgonVoiceParticipant,
    pub track: ArgonVoiceTrack,
    /// False for participant-only events; `track` is then zeroed and must be ignored.
    pub has_track: bool,
}

/// A consistent view of the room at one instant.
///
/// String ownership: rule B. Free with [`argon_voice_snapshot_free`], exactly once.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ArgonVoiceSnapshot {
    pub participants: *const ArgonVoiceParticipant,
    pub participant_count: u32,
    /// Every track of every participant, flattened. Group by
    /// [`ArgonVoiceTrack::owner_identity`].
    pub tracks: *const ArgonVoiceTrack,
    pub track_count: u32,
    /// One of the `ARGON_VOICE_STATE_*` constants.
    pub connection_state: i32,
    pub rtt_ms: i32,
}

// ---------------------------------------------------------------------------
// Callback types
// ---------------------------------------------------------------------------

/// Raised whenever the connection state or the round-trip time changes.
///
/// `rtt_ms` is [`ARGON_VOICE_RTT_UNKNOWN`] until an ICE candidate pair reports one.
/// Invoked on a tokio worker thread.
pub type ArgonVoiceStatusCallback =
    unsafe extern "C" fn(user_data: *mut c_void, state: i32, rtt_ms: i32);

/// Raised whenever the set of active speakers changes. `count` may be 0, which
/// means "nobody is speaking" and should clear the map on the C# side.
/// `levels` is only valid for the duration of the call.
/// Invoked on a tokio worker thread.
pub type ArgonVoiceLevelsCallback =
    unsafe extern "C" fn(user_data: *mut c_void, levels: *const ArgonVoiceLevel, count: u32);

/// Raised for every change to the room model. Optional: pass null at create time to
/// opt out entirely, and the engine will not build the payloads at all.
/// `event` is only valid for the duration of the call.
/// Invoked on a tokio worker thread.
pub type ArgonVoiceRoomEventCallback =
    unsafe extern "C" fn(user_data: *mut c_void, event: *const ArgonVoiceRoomEvent);

// ---------------------------------------------------------------------------
// Handle
// ---------------------------------------------------------------------------

/// Opaque engine handle. Created by [`argon_voice_create`], released by
/// [`argon_voice_destroy`]. Not a C# object — never let the GC see it as anything
/// other than an `IntPtr`.
#[repr(C)]
pub struct ArgonVoiceHandle {
    _private: [u8; 0],
}

/// Turns a panic into an error code. Every extern fn body goes through this.
#[inline]
fn guard<F: FnOnce() -> i32>(f: F) -> i32 {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(code) => code,
        Err(_) => {
            log::error!("argon-voice: panic caught at the FFI boundary");
            ARGON_VOICE_ERR_PANIC
        }
    }
}

/// # Safety
/// `handle` must be a pointer previously returned by [`argon_voice_create`] and
/// not yet passed to [`argon_voice_destroy`].
#[inline]
unsafe fn engine<'a>(handle: *mut ArgonVoiceHandle) -> Option<&'a Engine> {
    if handle.is_null() {
        None
    } else {
        Some(&*(handle as *const Engine))
    }
}

/// # Safety
/// `s` must be null or a NUL-terminated UTF-8 string.
#[inline]
unsafe fn owned_str(s: *const c_char) -> Option<String> {
    if s.is_null() {
        return None;
    }
    CStr::from_ptr(s).to_str().ok().map(str::to_owned)
}

// ---------------------------------------------------------------------------
// ABI
// ---------------------------------------------------------------------------

/// ABI version. Bump on any breaking change to the functions below; the C# side
/// asserts on it at startup so a stale `.so` in the APK fails loudly instead of
/// corrupting memory.
///
/// * 1 — status + levels only.
/// * 2 — added the room-event callback, the room model structs and the snapshot
///   API. `argon_voice_create` gained a parameter, so this is a hard break.
/// * 3 — audio I/O moved out of libwebrtc and into the caller:
///   [`argon_voice_push_capture`] and [`argon_voice_pull_playout`]. The signatures
///   from v2 are unchanged, but a v2 host against a v3 library would connect to a
///   room and then sit in silence, which is worse than failing, so this is a break.
pub const ARGON_VOICE_ABI_VERSION: u32 = 3;

/// Returns [`ARGON_VOICE_ABI_VERSION`].
#[no_mangle]
pub extern "C" fn argon_voice_abi_version() -> u32 {
    ARGON_VOICE_ABI_VERSION
}

/// Routes Rust `log` output to logcat under the tag `argon-voice`.
///
/// Optional, idempotent, and a no-op off Android. Call once before
/// [`argon_voice_create`] if you want LiveKit's logs in `adb logcat`.
///
/// `level`: 0 = off, 1 = error, 2 = warn, 3 = info, 4 = debug, 5 = trace.
#[no_mangle]
pub extern "C" fn argon_voice_init_logging(level: i32) -> i32 {
    guard(|| {
        crate::logging::init(level);
        ARGON_VOICE_OK
    })
}

/// Android only: binds libwebrtc to the JavaVM and the application `Context`.
///
/// **Call this once, before [`argon_voice_create`].** libwebrtc's Android audio
/// device module is half Java and cannot be constructed without both. Do not rely
/// on `JNI_OnLoad`: the CLR resolves `DllImport` with a plain `dlopen`, which never
/// invokes it.
///
/// From C#:
///
/// ```csharp
/// argon_voice_android_init(
///     (void*)Java.Interop.JniEnvironment.EnvironmentPointer,
///     (void*)Android.App.Application.Context.Handle);
/// ```
///
/// `LiveKitVoiceEngine` already does this in its constructor under `#if ANDROID`.
///
/// If it is skipped, [`argon_voice_create`] falls back to
/// `JNI_GetCreatedJavaVMs` + `ActivityThread.currentApplication()`, which usually
/// works but is not guaranteed on hardened images.
///
/// Idempotent. No-op (and always [`ARGON_VOICE_OK`]) off Android.
///
/// # Safety
/// `jni_env` must be a valid `JNIEnv*` for the calling thread and `context` a
/// valid local or global `jobject` reference to an `android.content.Context`.
/// Both references are borrowed, never freed.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_android_init(
    jni_env: *mut c_void,
    context: *mut c_void,
) -> i32 {
    guard(|| crate::platform::init_with(jni_env, context))
}

/// Creates the engine. Does not connect.
///
/// The callbacks are stored for the lifetime of the handle and invoked from tokio
/// worker threads. `user_data` is passed back verbatim and is never dereferenced by
/// Rust; on the C# side it is a `GCHandle.ToIntPtr` of the managed engine.
///
/// `status_cb` and `levels_cb` are required. `room_event_cb` may be null, in which
/// case the engine skips building room-model payloads entirely — the mirror behind
/// [`argon_voice_snapshot`] is still maintained.
///
/// Returns null on failure — check `out_error` for the reason.
///
/// # Safety
/// The callbacks must remain valid until [`argon_voice_destroy`] returns. In C#
/// that means the `[UnmanagedCallersOnly]` methods (always valid) plus a
/// `GCHandle` for `user_data` that is only freed after destroy.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_create(
    status_cb: Option<ArgonVoiceStatusCallback>,
    levels_cb: Option<ArgonVoiceLevelsCallback>,
    room_event_cb: Option<ArgonVoiceRoomEventCallback>,
    user_data: *mut c_void,
    out_error: *mut i32,
) -> *mut ArgonVoiceHandle {
    let mut error = ARGON_VOICE_OK;

    let handle = catch_unwind(AssertUnwindSafe(|| {
        let (status_cb, levels_cb) = match (status_cb, levels_cb) {
            (Some(s), Some(l)) => (s, l),
            _ => {
                error = ARGON_VOICE_ERR_ARG;
                return ptr::null_mut();
            }
        };

        // Bind libwebrtc to the JVM before any Room / PeerConnectionFactory work.
        // No-op off Android.
        let platform = crate::platform::ensure_initialized();
        if platform != ARGON_VOICE_OK {
            error = platform;
            return ptr::null_mut();
        }

        match Engine::start(status_cb, levels_cb, room_event_cb, user_data as usize) {
            Ok(engine) => Box::into_raw(Box::new(engine)) as *mut ArgonVoiceHandle,
            Err(code) => {
                error = code;
                ptr::null_mut()
            }
        }
    }))
    .unwrap_or_else(|_| {
        error = ARGON_VOICE_ERR_PANIC;
        ptr::null_mut()
    });

    if !out_error.is_null() {
        *out_error = error;
    }
    handle
}

/// Queues a connect. Returns as soon as the request is accepted; the outcome
/// arrives on the status callback (`Connecting` → `Connected`, or `Failed`).
///
/// Calling this while already connected replaces the session: the old room is
/// closed first.
///
/// # Safety
/// `handle` must be live; `url` and `token` must be NUL-terminated UTF-8.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_connect(
    handle: *mut ArgonVoiceHandle,
    url: *const c_char,
    token: *const c_char,
) -> i32 {
    guard(|| {
        let Some(engine) = engine(handle) else {
            return ARGON_VOICE_ERR_HANDLE;
        };
        let (Some(url), Some(token)) = (owned_str(url), owned_str(token)) else {
            return ARGON_VOICE_ERR_ARG;
        };
        engine.post(Command::Connect { url, token })
    })
}

/// Queues a disconnect. The status callback reports `Disconnected` once the room
/// is actually closed. Safe to call when already disconnected.
///
/// # Safety
/// `handle` must be live.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_disconnect(handle: *mut ArgonVoiceHandle) -> i32 {
    guard(|| match engine(handle) {
        Some(engine) => engine.post(Command::Disconnect),
        None => ARGON_VOICE_ERR_HANDLE,
    })
}

/// Enables or disables microphone capture.
///
/// The first `true` creates and publishes the local audio track; subsequent calls
/// just mute/unmute it, which is what the SFU and the other clients expect.
/// State is remembered across connects: setting it while disconnected applies on
/// the next successful connect.
///
/// # Safety
/// `handle` must be live.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_set_microphone(
    handle: *mut ArgonVoiceHandle,
    enabled: bool,
) -> i32 {
    guard(|| match engine(handle) {
        Some(engine) => engine.post(Command::SetMicrophone(enabled)),
        None => ARGON_VOICE_ERR_HANDLE,
    })
}

/// Enables or disables deafen (stop hearing everyone).
///
/// Implemented as unsubscribe-from-all-remote-audio, so it also stops the
/// downstream bandwidth rather than merely muting the speaker. Speaking levels
/// keep arriving while deafened — they come over the signalling channel, not the
/// media path — which is what the UI wants.
///
/// # Safety
/// `handle` must be live.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_set_deafened(
    handle: *mut ArgonVoiceHandle,
    deafened: bool,
) -> i32 {
    guard(|| match engine(handle) {
        Some(engine) => engine.post(Command::SetDeafened(deafened)),
        None => ARGON_VOICE_ERR_HANDLE,
    })
}

// ---------------------------------------------------------------------------
// Audio I/O
// ---------------------------------------------------------------------------
//
// This library does not open the microphone or the speaker. It cannot: libwebrtc's
// Android audio device module is half Java and aborts the process when an embedder
// drives it (README, "Replacing PlatformAudio"). The caller owns both devices and
// moves the samples across this boundary.
//
// Both functions take the format as arguments rather than assuming it, so a
// mismatch is an error code instead of noise. Ask for the required values with
// `argon_voice_audio_sample_rate` and `argon_voice_audio_channels` rather than
// hard-coding them.

/// The sample rate both audio functions require, in Hz.
///
/// Configure `AudioRecord` and `AudioTrack` with this. It is what libwebrtc runs
/// internally, so anything else would mean resampling twice.
#[no_mangle]
pub extern "C" fn argon_voice_audio_sample_rate() -> u32 {
    crate::audio::SAMPLE_RATE
}

/// The channel count both audio functions require.
#[no_mangle]
pub extern "C" fn argon_voice_audio_channels() -> u32 {
    crate::audio::CHANNELS
}

/// Hands captured microphone audio to the engine.
///
/// Interleaved 16-bit PCM. `samples_per_channel` is free — whatever `AudioRecord`
/// returned — because the engine regroups into the 10 ms frames LiveKit wants.
///
/// Non-blocking, and safe to call from a real-time recording thread: it copies into
/// a bounded queue and returns. When nothing is published, or when the encoder has
/// fallen more than 200 ms behind, the oldest audio is dropped rather than queued.
/// That is deliberate — late audio is not worth delivering — and it is reported in
/// logcat, not through the return value.
///
/// Returns [`ARGON_VOICE_OK`] even when the samples are discarded. The only errors
/// are a dead handle or a format this library does not speak.
///
/// # Safety
/// `handle` must be live. `samples` must point to at least
/// `samples_per_channel * channels` readable `i16`s.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_push_capture(
    handle: *mut ArgonVoiceHandle,
    samples: *const i16,
    samples_per_channel: u32,
    sample_rate: u32,
    channels: u32,
) -> i32 {
    guard(|| {
        let Some(engine) = engine(handle) else {
            return ARGON_VOICE_ERR_HANDLE;
        };

        if sample_rate != crate::audio::SAMPLE_RATE || channels != crate::audio::CHANNELS {
            return ARGON_VOICE_ERR_ARG;
        }

        if samples_per_channel == 0 {
            return ARGON_VOICE_OK;
        }

        if samples.is_null() {
            return ARGON_VOICE_ERR_ARG;
        }

        let len = samples_per_channel as usize * channels as usize;
        engine.audio().push_capture(std::slice::from_raw_parts(samples, len));
        ARGON_VOICE_OK
    })
}

/// Fills `samples` with everything the engine wants played, mixed.
///
/// Interleaved 16-bit PCM, exactly `samples_per_channel * channels` values, always
/// fully written — silence when there is nothing to play, so the buffer never
/// carries stale audio and the caller never has to check.
///
/// Non-blocking, and safe to call from a real-time playback thread. Call it from
/// the thread that writes to `AudioTrack`, immediately before each write: that
/// write blocks until the device has room, which is what paces this and keeps the
/// engine on the speaker's clock rather than on a timer of its own.
///
/// # Safety
/// `handle` must be live. `samples` must point to at least
/// `samples_per_channel * channels` writable `i16`s.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_pull_playout(
    handle: *mut ArgonVoiceHandle,
    samples: *mut i16,
    samples_per_channel: u32,
    sample_rate: u32,
    channels: u32,
) -> i32 {
    guard(|| {
        let Some(engine) = engine(handle) else {
            return ARGON_VOICE_ERR_HANDLE;
        };

        if sample_rate != crate::audio::SAMPLE_RATE || channels != crate::audio::CHANNELS {
            return ARGON_VOICE_ERR_ARG;
        }

        if samples_per_channel == 0 {
            return ARGON_VOICE_OK;
        }

        if samples.is_null() {
            return ARGON_VOICE_ERR_ARG;
        }

        let len = samples_per_channel as usize * channels as usize;
        engine.audio().pull_playout(std::slice::from_raw_parts_mut(samples, len));
        ARGON_VOICE_OK
    })
}

/// Returns the current room model as a single owned allocation, or null.
///
/// Exists so a late subscriber — a screen opened mid-call, or the UI after a
/// reconnect — can render the roster without waiting for deltas it already missed.
/// Reads a plain-data mirror under a short read lock; it does not touch the LiveKit
/// SDK and does not block the engine.
///
/// The returned view may be *newer* than the last event the consumer has drained,
/// never older. Treat it as authoritative and rebuild from it.
///
/// # Safety
/// `handle` must be live. The result must be released with exactly one call to
/// [`argon_voice_snapshot_free`], and nothing inside it may be freed separately.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_snapshot(
    handle: *mut ArgonVoiceHandle,
) -> *mut ArgonVoiceSnapshot {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(engine) = engine(handle) else {
            return ptr::null_mut();
        };
        SnapshotBox::build(engine.roster())
    }))
    .unwrap_or_else(|_| {
        log::error!("argon-voice: panic caught in argon_voice_snapshot");
        ptr::null_mut()
    })
}

/// Releases a snapshot returned by [`argon_voice_snapshot`]. Null is a no-op.
///
/// # Safety
/// `snapshot` must be a pointer from [`argon_voice_snapshot`] that has not already
/// been freed. Double-free is undefined.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_snapshot_free(snapshot: *mut ArgonVoiceSnapshot) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        SnapshotBox::release(snapshot);
    }));
}

/// Closes the room, stops the tokio runtime and frees the handle.
///
/// Blocks until the engine thread has joined, which is the point: once this
/// returns, no callback is running and none will start, so the C# side can safely
/// free the `GCHandle` behind `user_data`. Never call it from inside a callback.
/// Passing null is a no-op.
///
/// Outstanding snapshots stay valid — they own their memory — but must still be
/// freed.
///
/// # Safety
/// `handle` must be a pointer from [`argon_voice_create`] that has not already
/// been destroyed. Double-destroy is undefined.
#[no_mangle]
pub unsafe extern "C" fn argon_voice_destroy(handle: *mut ArgonVoiceHandle) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return;
        }
        let engine = Box::from_raw(handle as *mut Engine);
        engine.shutdown();
    }));
}
