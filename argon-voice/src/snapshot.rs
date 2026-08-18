//! Owned C-visible views of the room model.
//!
//! Two consumers, two lifetimes:
//!
//! * [`Arena`] backs the *borrowed* payloads handed to callbacks. It lives on the
//!   actor's stack for the duration of one callback invocation and is dropped the
//!   moment the callback returns — which is exactly what rule A in
//!   [`crate::ffi`] promises.
//! * [`SnapshotBox`] backs the *owned* payload returned by
//!   `argon_voice_snapshot`. One allocation, released by one
//!   `argon_voice_snapshot_free`.
//!
//! Both rely on the same property: moving a `CString` moves a pointer, not the
//! bytes, so pointers taken from a `Vec<CString>` survive the vector growing and
//! survive the whole arena being moved into a `Box`.

use std::ffi::{c_char, CString};
use std::sync::RwLock;

use crate::ffi::{ArgonVoiceParticipant, ArgonVoiceSnapshot, ArgonVoiceTrack};
use crate::roster::{ParticipantState, Roster, TrackState};

/// Keeps NUL-terminated copies of every string handed across the boundary alive
/// for as long as the pointers to them are in use.
#[derive(Default)]
pub struct Arena {
    strings: Vec<CString>,
}

impl Arena {
    pub fn with_capacity(capacity: usize) -> Self {
        Self { strings: Vec::with_capacity(capacity) }
    }

    /// Interns `value` and returns a pointer valid for the arena's lifetime.
    ///
    /// A string containing an interior NUL cannot be represented in C, so it is
    /// replaced by the empty string rather than dropping the whole record — losing
    /// a display name is better than losing a participant.
    pub fn intern(&mut self, value: &str) -> *const c_char {
        let owned = CString::new(value).unwrap_or_default();
        self.strings.push(owned);
        // Safe: `Vec` may reallocate, but that moves the CString struct, not the
        // heap buffer it points at.
        self.strings[self.strings.len() - 1].as_ptr()
    }

    pub fn participant(&mut self, state: &ParticipantState) -> ArgonVoiceParticipant {
        ArgonVoiceParticipant {
            identity: self.intern(&state.identity),
            sid: self.intern(&state.sid),
            name: self.intern(&state.name),
            metadata: self.intern(&state.metadata),
            is_local: state.is_local,
            is_speaking: state.is_speaking,
            is_muted: state.is_muted,
            connection_quality: state.connection_quality,
            audio_level: state.audio_level,
        }
    }

    pub fn track(&mut self, state: &TrackState) -> ArgonVoiceTrack {
        ArgonVoiceTrack {
            sid: self.intern(&state.sid),
            name: self.intern(&state.name),
            owner_identity: self.intern(&state.owner_identity),
            kind: state.kind,
            source: state.source,
            muted: state.muted,
            subscribed: state.subscribed,
            is_local: state.is_local,
        }
    }

    /// A zeroed track, for events that do not carry one.
    pub fn empty_track(&mut self) -> ArgonVoiceTrack {
        let empty = self.intern("");
        ArgonVoiceTrack {
            sid: empty,
            name: empty,
            owner_identity: empty,
            kind: crate::ffi::ARGON_VOICE_TRACK_KIND_UNKNOWN,
            source: crate::ffi::ARGON_VOICE_SOURCE_UNKNOWN,
            muted: false,
            subscribed: false,
            is_local: false,
        }
    }
}

/// The allocation behind `argon_voice_snapshot`.
///
/// `#[repr(C)]` with `header` first, so the raw pointer we hand out is both a valid
/// `*mut ArgonVoiceSnapshot` for the caller and a valid `*mut SnapshotBox` for us to
/// reconstruct in `release`.
#[repr(C)]
pub struct SnapshotBox {
    header: ArgonVoiceSnapshot,
    /// Backing storage. Never read directly; the header points into these.
    _arena: Arena,
    participants: Vec<ArgonVoiceParticipant>,
    tracks: Vec<ArgonVoiceTrack>,
}

impl SnapshotBox {
    /// Copies the mirror into a fresh owned allocation. Holds the read lock only
    /// while copying.
    pub fn build(roster: &RwLock<Roster>) -> *mut ArgonVoiceSnapshot {
        let (participants, tracks, connection_state, rtt_ms, arena) = {
            let roster = match roster.read() {
                Ok(guard) => guard,
                // A writer panicked. The mirror may be torn; report empty rather
                // than hand out something half-updated.
                Err(poisoned) => poisoned.into_inner(),
            };

            let track_count: usize = roster.participants.values().map(|p| p.tracks.len()).sum();
            // 4 strings per participant, 3 per track.
            let mut arena =
                Arena::with_capacity(roster.participants.len() * 4 + track_count * 3 + 1);

            let mut participants = Vec::with_capacity(roster.participants.len());
            let mut tracks = Vec::with_capacity(track_count);

            for state in roster.participants.values() {
                participants.push(arena.participant(state));
                for track in state.tracks.values() {
                    tracks.push(arena.track(track));
                }
            }

            (participants, tracks, roster.connection_state, roster.rtt_ms, arena)
        };

        let mut boxed = Box::new(SnapshotBox {
            header: ArgonVoiceSnapshot {
                participants: std::ptr::null(),
                participant_count: 0,
                tracks: std::ptr::null(),
                track_count: 0,
                connection_state,
                rtt_ms,
            },
            _arena: arena,
            participants,
            tracks,
        });

        // Fill in the header only after the move into the Box: the vectors' heap
        // buffers do not move, but taking the pointers afterwards keeps that
        // reasoning local instead of implicit.
        let participants_ptr = boxed.participants.as_ptr();
        let participant_count = boxed.participants.len() as u32;
        let tracks_ptr = boxed.tracks.as_ptr();
        let track_count = boxed.tracks.len() as u32;

        boxed.header.participants = participants_ptr;
        boxed.header.participant_count = participant_count;
        boxed.header.tracks = tracks_ptr;
        boxed.header.track_count = track_count;

        Box::into_raw(boxed) as *mut ArgonVoiceSnapshot
    }

    /// # Safety
    /// `ptr` must have come from [`Self::build`] and not yet been released.
    pub unsafe fn release(ptr: *mut ArgonVoiceSnapshot) {
        if ptr.is_null() {
            return;
        }
        drop(Box::from_raw(ptr as *mut SnapshotBox));
    }
}
