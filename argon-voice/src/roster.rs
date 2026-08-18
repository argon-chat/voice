//! The mirrored view of the room.
//!
//! LiveKit's own `Room` is the source of truth, but it is owned exclusively by the
//! actor thread and its accessors hand back live SDK types. `argon_voice_snapshot`
//! is called from whatever thread the app feels like, so instead of reaching into
//! the `Room` from outside, the actor maintains this plain-data mirror under an
//! `RwLock` and the snapshot reads that.
//!
//! The mirror is written from exactly the same handlers that emit the delta events,
//! so a snapshot is always consistent with *some* prefix of the event stream — it
//! may be ahead of what the consumer has drained, never behind. Consumers should
//! treat a snapshot as authoritative and rebuild from it.

use std::collections::HashMap;

use livekit::prelude::*;

use crate::ffi::{
    ARGON_VOICE_QUALITY_EXCELLENT, ARGON_VOICE_QUALITY_GOOD, ARGON_VOICE_QUALITY_LOST,
    ARGON_VOICE_QUALITY_POOR, ARGON_VOICE_RTT_UNKNOWN, ARGON_VOICE_SOURCE_CAMERA,
    ARGON_VOICE_SOURCE_MICROPHONE, ARGON_VOICE_SOURCE_SCREENSHARE,
    ARGON_VOICE_SOURCE_SCREENSHARE_AUDIO, ARGON_VOICE_SOURCE_UNKNOWN,
    ARGON_VOICE_STATE_DISCONNECTED, ARGON_VOICE_TRACK_KIND_AUDIO, ARGON_VOICE_TRACK_KIND_VIDEO,
};

#[derive(Clone, Debug, Default)]
pub struct TrackState {
    pub sid: String,
    pub name: String,
    /// Identity of the participant that published it. Lets the snapshot ship one
    /// flat track array instead of a nested shape.
    pub owner_identity: String,
    pub kind: i32,
    pub source: i32,
    pub muted: bool,
    /// Remote tracks: are we receiving it. Local tracks: always true.
    pub subscribed: bool,
    pub is_local: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ParticipantState {
    /// The LiveKit identity, verbatim. Not parsed, not validated, not a Guid.
    pub identity: String,
    pub sid: String,
    pub name: String,
    pub metadata: String,
    pub is_local: bool,
    pub is_speaking: bool,
    /// True when the participant has no unmuted audio publication — i.e. nothing
    /// they publish can currently be heard. A participant that has not published a
    /// microphone at all counts as muted.
    pub is_muted: bool,
    pub connection_quality: i32,
    pub audio_level: f32,
    pub tracks: HashMap<String, TrackState>,
}

impl ParticipantState {
    /// Recomputes [`Self::is_muted`] from the current publications.
    /// Returns true if the value changed.
    pub fn refresh_muted(&mut self) -> bool {
        let audible = self
            .tracks
            .values()
            .any(|track| track.kind == ARGON_VOICE_TRACK_KIND_AUDIO && !track.muted);
        let muted = !audible;
        let changed = muted != self.is_muted;
        self.is_muted = muted;
        changed
    }
}

#[derive(Debug)]
pub struct Roster {
    pub participants: HashMap<String, ParticipantState>,
    pub connection_state: i32,
    pub rtt_ms: i32,
}

impl Default for Roster {
    fn default() -> Self {
        Self {
            participants: HashMap::new(),
            connection_state: ARGON_VOICE_STATE_DISCONNECTED,
            rtt_ms: ARGON_VOICE_RTT_UNKNOWN,
        }
    }
}

impl Roster {
    pub fn clear(&mut self) {
        self.participants.clear();
    }
}

// ---------------------------------------------------------------------------
// Conversions from the SDK's live types
// ---------------------------------------------------------------------------

pub fn quality_code(quality: ConnectionQuality) -> i32 {
    match quality {
        ConnectionQuality::Excellent => ARGON_VOICE_QUALITY_EXCELLENT,
        ConnectionQuality::Good => ARGON_VOICE_QUALITY_GOOD,
        ConnectionQuality::Poor => ARGON_VOICE_QUALITY_POOR,
        ConnectionQuality::Lost => ARGON_VOICE_QUALITY_LOST,
    }
}

pub fn kind_code(kind: TrackKind) -> i32 {
    match kind {
        TrackKind::Audio => ARGON_VOICE_TRACK_KIND_AUDIO,
        TrackKind::Video => ARGON_VOICE_TRACK_KIND_VIDEO,
    }
}

pub fn source_code(source: TrackSource) -> i32 {
    match source {
        TrackSource::Camera => ARGON_VOICE_SOURCE_CAMERA,
        TrackSource::Microphone => ARGON_VOICE_SOURCE_MICROPHONE,
        TrackSource::Screenshare => ARGON_VOICE_SOURCE_SCREENSHARE,
        TrackSource::ScreenshareAudio => ARGON_VOICE_SOURCE_SCREENSHARE_AUDIO,
        TrackSource::Unknown => ARGON_VOICE_SOURCE_UNKNOWN,
    }
}

/// Snapshots a publication. `subscribed` is only meaningful for remote tracks; it
/// is reported as `true` for local ones, where "am I receiving this" is not a
/// question that has an answer.
pub fn track_state(
    publication: &TrackPublication,
    owner_identity: &str,
    is_local: bool,
) -> TrackState {
    let subscribed = match publication {
        TrackPublication::Remote(remote) => remote.is_subscribed(),
        TrackPublication::Local(_) => true,
    };

    TrackState {
        sid: publication.sid().as_str().to_owned(),
        name: publication.name(),
        owner_identity: owner_identity.to_owned(),
        kind: kind_code(publication.kind()),
        source: source_code(publication.source()),
        muted: publication.is_muted(),
        subscribed,
        is_local,
    }
}

/// Snapshots a participant and everything it currently publishes.
pub fn participant_state(participant: &Participant) -> ParticipantState {
    let identity = participant.identity().as_str().to_owned();
    let is_local = matches!(participant, Participant::Local(_));

    let tracks: HashMap<String, TrackState> = participant
        .track_publications()
        .values()
        .map(|publication| {
            let state = track_state(publication, &identity, is_local);
            (state.sid.clone(), state)
        })
        .collect();

    let mut state = ParticipantState {
        identity,
        sid: participant.sid().as_str().to_owned(),
        name: participant.name(),
        metadata: participant.metadata(),
        is_local,
        is_speaking: participant.is_speaking(),
        is_muted: true,
        connection_quality: quality_code(participant.connection_quality()),
        audio_level: participant.audio_level().clamp(0.0, 1.0),
        tracks,
    };
    state.refresh_muted();
    state
}
