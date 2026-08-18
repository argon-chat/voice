//! The engine actor.
//!
//! One OS thread owns one tokio multi-thread runtime, which owns exactly one
//! `livekit::Room`. Every mutation arrives as a [`Command`] on an unbounded
//! channel, so the FFI functions never block, never lock, and never touch LiveKit
//! state directly. That single-owner arrangement is the whole reason this binding
//! needs no `Mutex<Room>` and no re-entrancy rules beyond "don't call destroy from
//! a callback".
//!
//! The actor also maintains the plain-data mirror in [`crate::roster`], which is
//! the only room state readable from other threads (via `argon_voice_snapshot`).
//! Mirror writes and delta emission happen in the same place, so they cannot drift.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_void, CStr, CString};
use std::sync::{mpsc as std_mpsc, Arc, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use livekit::options::TrackPublishOptions;
use livekit::prelude::*;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::stats::RtcStats;
use livekit::{Room, RoomEvent, RoomOptions};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;

use crate::audio::{self, AudioBridge, FrameRing};

use crate::ffi::{
    ArgonVoiceLevel, ArgonVoiceLevelsCallback, ArgonVoiceRoomEvent, ArgonVoiceRoomEventCallback,
    ArgonVoiceStatusCallback, ARGON_VOICE_ERR_CLOSED, ARGON_VOICE_ERR_RUNTIME,
    ARGON_VOICE_EVENT_PARTICIPANT_JOINED, ARGON_VOICE_EVENT_PARTICIPANT_LEFT,
    ARGON_VOICE_EVENT_PARTICIPANT_STATE, ARGON_VOICE_EVENT_PARTICIPANT_UPDATED,
    ARGON_VOICE_EVENT_ROOM_RESET, ARGON_VOICE_EVENT_TRACK_MUTED,
    ARGON_VOICE_EVENT_TRACK_PUBLISHED, ARGON_VOICE_EVENT_TRACK_SUBSCRIBED,
    ARGON_VOICE_EVENT_TRACK_UNMUTED, ARGON_VOICE_EVENT_TRACK_UNPUBLISHED,
    ARGON_VOICE_EVENT_TRACK_UNSUBSCRIBED, ARGON_VOICE_OK, ARGON_VOICE_RTT_UNKNOWN,
    ARGON_VOICE_STATE_CONNECTED, ARGON_VOICE_STATE_CONNECTING, ARGON_VOICE_STATE_DISCONNECTED,
    ARGON_VOICE_STATE_FAILED, ARGON_VOICE_STATE_RECONNECTING,
};
use crate::roster::{self, ParticipantState, Roster, TrackState};
use crate::snapshot::Arena;

/// How often speaking levels are measured and reported, in the absence of anything else asking.
///
/// 20 Hz. Faster than the eye resolves on a meter, and slow enough that a quiet room costs nothing
/// once the deadband below has settled.
const LEVEL_INTERVAL: Duration = Duration::from_millis(50);

/// How much a level has to move before it is worth waking the host for.
const LEVEL_EPSILON: f32 = 0.02;

/// How often the ICE candidate pair is polled for a round-trip time.
const RTT_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Give up on a stats poll rather than let it wedge the RTT task.
const RTT_POLL_TIMEOUT: Duration = Duration::from_secs(3);
/// Name the published track carries in the SFU. Purely cosmetic.
const MIC_TRACK_NAME: &str = "microphone";

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

pub enum Command {
    Connect { url: String, token: String },
    Disconnect,
    SetMicrophone(bool),
    SetDeafened(bool),
    Shutdown,
}

/// Results of work the actor farmed out so that a slow network call never stalls
/// command processing. `generation` discards results from a session the user has
/// already moved on from.
enum Internal {
    Connected {
        generation: u64,
        // `livekit::Room` is not Clone, and the RTT poller needs its own reference.
        room: Arc<Room>,
        events: mpsc::UnboundedReceiver<RoomEvent>,
    },
    ConnectFailed {
        generation: u64,
        error: String,
    },
    Rtt {
        generation: u64,
        rtt_ms: i32,
    },
}

// ---------------------------------------------------------------------------
// Callback plumbing
// ---------------------------------------------------------------------------

/// The C function pointers plus the opaque `user_data`.
///
/// `user_data` is carried as `usize` rather than `*mut c_void` purely so this is
/// `Send`; it is never dereferenced on the Rust side. The caller guarantees (see
/// `argon_voice_destroy`) that the pointers outlive the actor.
#[derive(Clone, Copy)]
struct Callbacks {
    status: ArgonVoiceStatusCallback,
    levels: ArgonVoiceLevelsCallback,
    room_event: Option<ArgonVoiceRoomEventCallback>,
    user_data: usize,
}

unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

impl Callbacks {
    fn status(&self, state: i32, rtt_ms: i32) {
        // A panic inside the managed callback would unwind through the CLR's
        // reverse P/Invoke stub, which is undefined behaviour. UnmanagedCallersOnly
        // methods on the C# side must not throw either — but belt and braces.
        let cb = self.status;
        let ud = self.user_data as *mut c_void;
        let _ = std::panic::catch_unwind(|| unsafe { cb(ud, state, rtt_ms) });
    }

    fn levels(&self, entries: &[ArgonVoiceLevel]) {
        let cb = self.levels;
        let ud = self.user_data as *mut c_void;
        let ptr = entries.as_ptr();
        let len = entries.len() as u32;
        let _ = std::panic::catch_unwind(|| unsafe { cb(ud, ptr, len) });
    }

    fn room_event(&self, event: &ArgonVoiceRoomEvent) {
        let Some(cb) = self.room_event else { return };
        let ud = self.user_data as *mut c_void;
        let ptr = event as *const ArgonVoiceRoomEvent;
        let _ = std::panic::catch_unwind(|| unsafe { cb(ud, ptr) });
    }

    fn wants_room_events(&self) -> bool {
        self.room_event.is_some()
    }
}

// ---------------------------------------------------------------------------
// Engine handle (what the FFI pointer actually points at)
// ---------------------------------------------------------------------------

pub struct Engine {
    cmd_tx: mpsc::UnboundedSender<Command>,
    thread: std::sync::Mutex<Option<JoinHandle<()>>>,
    roster: Arc<RwLock<Roster>>,
    audio: Arc<AudioBridge>,
}

impl Engine {
    pub fn start(
        status: ArgonVoiceStatusCallback,
        levels: ArgonVoiceLevelsCallback,
        room_event: Option<ArgonVoiceRoomEventCallback>,
        user_data: usize,
    ) -> Result<Self, i32> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let callbacks = Callbacks { status, levels, room_event, user_data };
        let roster = Arc::new(RwLock::new(Roster::default()));
        let actor_roster = Arc::clone(&roster);
        // Shared with the FFI push/pull entry points, which reach it through the
        // handle without going near the actor.
        let audio = Arc::new(AudioBridge::new());
        let actor_audio = Arc::clone(&audio);

        // The spawned thread reports back whether the runtime came up, so that
        // argon_voice_create can fail synchronously instead of silently.
        let (ready_tx, ready_rx) = std_mpsc::channel::<bool>();

        let thread = std::thread::Builder::new()
            .name("argon-voice".into())
            .spawn(move || {
                // This thread runs the actor and therefore reaches the audio device
                // module directly; the workers below reach it through LiveKit.
                crate::platform::attach_current_thread();

                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("argon-voice-rt")
                    // Any thread that might touch the half-Java ADM has to be a
                    // thread the JVM knows about — see platform::attach_current_thread.
                    .on_thread_start(crate::platform::attach_current_thread)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        log::error!("argon-voice: tokio runtime failed to start: {e}");
                        let _ = ready_tx.send(false);
                        return;
                    }
                };
                let _ = ready_tx.send(true);
                runtime.block_on(Actor::new(callbacks, actor_roster, actor_audio).run(cmd_rx));
                // Shut the runtime down from this thread, outside any async
                // context, so no "Cannot drop a runtime in an async context" panic.
                runtime.shutdown_timeout(Duration::from_secs(5));
            })
            .map_err(|e| {
                log::error!("argon-voice: could not spawn engine thread: {e}");
                ARGON_VOICE_ERR_RUNTIME
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(true) => {
                Ok(Self { cmd_tx, thread: std::sync::Mutex::new(Some(thread)), roster, audio })
            }
            _ => {
                let _ = thread.join();
                Err(ARGON_VOICE_ERR_RUNTIME)
            }
        }
    }

    pub fn post(&self, cmd: Command) -> i32 {
        match self.cmd_tx.send(cmd) {
            Ok(()) => ARGON_VOICE_OK,
            Err(_) => ARGON_VOICE_ERR_CLOSED,
        }
    }

    /// The mirror behind `argon_voice_snapshot`.
    pub fn roster(&self) -> &RwLock<Roster> {
        &self.roster
    }

    /// Both audio directions, for `argon_voice_push_capture` /
    /// `argon_voice_pull_playout`. Reachable without touching the actor, because
    /// those two are called from real-time audio threads that must never queue
    /// behind a connect.
    pub fn audio(&self) -> &AudioBridge {
        &self.audio
    }

    /// Stops the actor and joins its thread. After this returns no callback can
    /// still be in flight, which is what lets C# free its `GCHandle`.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        let handle = self.thread.lock().ok().and_then(|mut g| g.take());
        if let Some(handle) = handle {
            if handle.join().is_err() {
                log::error!("argon-voice: engine thread panicked during shutdown");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Actor
// ---------------------------------------------------------------------------

struct Actor {
    cb: Callbacks,
    roster: Arc<RwLock<Roster>>,
    room: Option<Arc<Room>>,
    events: Option<mpsc::UnboundedReceiver<RoomEvent>>,
    /// Bumped on every connect/disconnect so late async results are discardable.
    generation: u64,
    /// Desired states. Survive reconnects and re-apply on connect.
    mic_enabled: bool,
    deafened: bool,
    /// Last values pushed to C#, so the callbacks only fire on real change.
    last_state: i32,
    last_rtt: i32,
    /// Identities currently flagged as speaking, so PARTICIPANT_STATE is only
    /// emitted on a transition rather than on every speaker update.
    speaking: HashSet<String>,
    /// Capture queue and playout mixer, shared with the FFI.
    audio: Arc<AudioBridge>,
    /// Held for as long as the mic is published. Dropping it does not stop the
    /// microphone — nothing here owns a device — it stops the track having a
    /// source.
    mic_source: Option<NativeAudioSource>,
    /// Feeds `mic_source` from the capture queue. Aborted when the mic goes away.
    capture_task: Option<tokio::task::JoinHandle<()>>,
    mic_track: Option<LocalAudioTrack>,
    mic_sid: Option<TrackSid>,
    /// One entry per subscribed remote audio track, keyed by track sid.
    remote_audio: HashMap<String, RemoteAudio>,
    /// Last levels handed to the host, so an unchanged room costs nothing.
    last_levels: HashMap<String, f32>,
}

/// A remote audio track being drained into the playout mixer.
struct RemoteAudio {
    /// Identifies the source inside libwebrtc's mixer.
    ssrc: i32,
    /// Whose track this is. Levels are reported per participant, not per track.
    identity: String,
    /// The same identity, ready for the ABI. Built once when the track is attached rather than
    /// every time a level is reported: that path runs 20 times a second for the length of the
    /// call, and the string it needs never changes.
    ///
    /// `None` only if the identity contains an interior NUL, which no Guid does — such a track
    /// simply never gets a meter, since nothing in the roster could match it anyway.
    identity_c: Option<CString>,
    /// Shared with the mixer; also where this track's speaking level is measured.
    ring: Arc<FrameRing>,
    /// Moves decoded frames from the LiveKit sink into the ring.
    task: tokio::task::JoinHandle<()>,
}

impl Actor {
    fn new(cb: Callbacks, roster: Arc<RwLock<Roster>>, audio: Arc<AudioBridge>) -> Self {
        Self {
            cb,
            roster,
            room: None,
            events: None,
            generation: 0,
            mic_enabled: false,
            deafened: false,
            last_state: ARGON_VOICE_STATE_DISCONNECTED,
            last_rtt: ARGON_VOICE_RTT_UNKNOWN,
            speaking: HashSet::new(),
            audio,
            mic_source: None,
            capture_task: None,
            mic_track: None,
            mic_sid: None,
            remote_audio: HashMap::new(),
            last_levels: HashMap::new(),
        }
    }

    async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<Command>) {
        let (int_tx, mut int_rx) = mpsc::unbounded_channel::<Internal>();
        let mut rtt_timer = tokio::time::interval(RTT_POLL_INTERVAL);
        rtt_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut level_timer = tokio::time::interval(LEVEL_INTERVAL);
        level_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            // `events` is only present while a room is live; when it is not, this
            // arm parks forever instead of busy-looping on None.
            let next_event = async {
                match self.events.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(Command::Shutdown) | None => break,
                        Some(cmd) => self.on_command(cmd, &int_tx).await,
                    }
                }
                internal = int_rx.recv() => {
                    if let Some(internal) = internal {
                        self.on_internal(internal).await;
                    }
                }
                event = next_event => {
                    match event {
                        Some(event) => self.on_room_event(event).await,
                        // Room dropped its dispatcher: treat as a hard disconnect.
                        None => {
                            self.events = None;
                            self.reset_roster();
                            self.emit_status(ARGON_VOICE_STATE_DISCONNECTED, ARGON_VOICE_RTT_UNKNOWN);
                        }
                    }
                }
                _ = rtt_timer.tick() => self.poll_rtt(&int_tx),
                _ = level_timer.tick() => self.publish_levels(),
            }
        }

        self.teardown().await;
        self.reset_roster();
        self.emit_status(ARGON_VOICE_STATE_DISCONNECTED, ARGON_VOICE_RTT_UNKNOWN);
    }

    // -- commands ----------------------------------------------------------

    async fn on_command(&mut self, cmd: Command, int_tx: &mpsc::UnboundedSender<Internal>) {
        match cmd {
            Command::Connect { url, token } => {
                self.teardown().await;
                self.reset_roster();
                self.generation += 1;
                let generation = self.generation;
                self.emit_status(ARGON_VOICE_STATE_CONNECTING, ARGON_VOICE_RTT_UNKNOWN);

                let int_tx = int_tx.clone();
                // Off the actor loop: Room::connect does signalling + ICE and can
                // take seconds. A Disconnect issued meanwhile must still be handled.
                tokio::spawn(async move {
                    // RoomOptions is #[non_exhaustive]; it can only be built from
                    // Default and then adjusted.
                    let mut options = RoomOptions::default();
                    options.auto_subscribe = true;
                    options.adaptive_stream = false;
                    options.dynacast = false;

                    let message = match Room::connect(&url, &token, options).await {
                        Ok((room, events)) => {
                            Internal::Connected { generation, room: Arc::new(room), events }
                        }
                        Err(e) => Internal::ConnectFailed { generation, error: e.to_string() },
                    };
                    let _ = int_tx.send(message);
                });
            }
            Command::Disconnect => {
                self.generation += 1;
                self.teardown().await;
                self.reset_roster();
                self.emit_status(ARGON_VOICE_STATE_DISCONNECTED, ARGON_VOICE_RTT_UNKNOWN);
                // Cleared too, or the deadband would suppress the first levels of the next call.
                self.last_levels.clear();
                self.emit_levels(&[]);
            }
            Command::SetMicrophone(enabled) => {
                self.mic_enabled = enabled;
                self.apply_microphone().await;
            }
            Command::SetDeafened(deafened) => {
                self.deafened = deafened;
                self.apply_deafen();
            }
            Command::Shutdown => {}
        }
    }

    async fn on_internal(&mut self, internal: Internal) {
        match internal {
            Internal::Connected { generation, room, events } => {
                if generation != self.generation {
                    // Superseded by a newer connect/disconnect; drop the room.
                    let _ = room.close().await;
                    return;
                }
                self.room = Some(room);
                self.events = Some(events);
                self.emit_status(ARGON_VOICE_STATE_CONNECTED, ARGON_VOICE_RTT_UNKNOWN);
                self.seed_roster();
                self.apply_microphone().await;
                self.apply_deafen();
            }
            Internal::ConnectFailed { generation, error } => {
                if generation != self.generation {
                    return;
                }
                log::error!("argon-voice: connect failed: {error}");
                self.emit_status(ARGON_VOICE_STATE_FAILED, ARGON_VOICE_RTT_UNKNOWN);
            }
            Internal::Rtt { generation, rtt_ms } => {
                if generation == self.generation && self.room.is_some() {
                    let state = self.last_state;
                    self.emit_status(state, rtt_ms);
                }
            }
        }
    }

    // -- room events -------------------------------------------------------

    async fn on_room_event(&mut self, event: RoomEvent) {
        match event {
            RoomEvent::ActiveSpeakersChanged { speakers } => {
                // Only the speaking transitions. The levels themselves are measured from the
                // decoded audio — see `publish_levels`.
                self.publish_speaking(&speakers);
            }
            RoomEvent::Connected { .. } | RoomEvent::Reconnected => {
                self.emit_status(ARGON_VOICE_STATE_CONNECTED, self.last_rtt);
                // A full reconnect re-issues track sids and re-subscribes
                // everything, so the mirror is rebuilt from scratch.
                self.seed_roster();
                self.apply_deafen();
            }
            RoomEvent::Reconnecting => {
                self.emit_status(ARGON_VOICE_STATE_RECONNECTING, ARGON_VOICE_RTT_UNKNOWN);
            }
            RoomEvent::Disconnected { reason } => {
                // Note: `livekit::DisconnectReason` (protocol) and
                // `livekit::prelude::DisconnectReason` (participant) are distinct
                // types with the same name. This event carries the protocol one.
                let state = if reason == livekit::DisconnectReason::ClientInitiated {
                    ARGON_VOICE_STATE_DISCONNECTED
                } else {
                    log::warn!("argon-voice: disconnected, reason {reason:?}");
                    ARGON_VOICE_STATE_FAILED
                };
                self.reset_roster();
                self.emit_status(state, ARGON_VOICE_RTT_UNKNOWN);
                // Cleared too, or the deadband would suppress the first levels of the next call.
                self.last_levels.clear();
                self.emit_levels(&[]);
            }
            RoomEvent::ConnectionStateChanged(state) => {
                let code = match state {
                    ConnectionState::Connected => ARGON_VOICE_STATE_CONNECTED,
                    ConnectionState::Reconnecting => ARGON_VOICE_STATE_RECONNECTING,
                    ConnectionState::Disconnected => ARGON_VOICE_STATE_DISCONNECTED,
                };
                let rtt = if code == ARGON_VOICE_STATE_CONNECTED {
                    self.last_rtt
                } else {
                    ARGON_VOICE_RTT_UNKNOWN
                };
                self.emit_status(code, rtt);
            }

            // -- roster ----------------------------------------------------
            RoomEvent::ParticipantConnected(participant) => {
                let state = roster::participant_state(&Participant::Remote(participant));
                self.upsert_participant(state, ARGON_VOICE_EVENT_PARTICIPANT_JOINED);
            }
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity().as_str().to_owned();
                self.speaking.remove(&identity);
                if let Some(state) = self.remove_participant(&identity) {
                    // Leaving does not always produce a TrackUnsubscribed per
                    // track, so the mixer sources are released from here too.
                    for sid in state.tracks.keys().cloned().collect::<Vec<_>>() {
                        self.detach_remote_audio(&sid);
                    }
                    self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_LEFT, &state, None);
                }
            }
            RoomEvent::ParticipantNameChanged { participant, .. }
            | RoomEvent::ParticipantMetadataChanged { participant, .. }
            | RoomEvent::ParticipantAttributesChanged { participant, .. }
            | RoomEvent::ParticipantPermissionChanged { participant, .. } => {
                let state = roster::participant_state(&participant);
                self.upsert_participant(state, ARGON_VOICE_EVENT_PARTICIPANT_UPDATED);
            }
            RoomEvent::ParticipantsUpdated { participants } => {
                for participant in &participants {
                    let state = roster::participant_state(participant);
                    self.upsert_participant(state, ARGON_VOICE_EVENT_PARTICIPANT_UPDATED);
                }
            }
            RoomEvent::ConnectionQualityChanged { quality, participant } => {
                let identity = participant.identity().as_str().to_owned();
                let code = roster::quality_code(quality);
                let updated = self.mutate_participant(&identity, |state| {
                    if state.connection_quality == code {
                        return false;
                    }
                    state.connection_quality = code;
                    true
                });
                if let Some(state) = updated {
                    self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_STATE, &state, None);
                }
            }

            // -- tracks ----------------------------------------------------
            RoomEvent::TrackPublished { publication, participant } => {
                let track = roster::track_state(
                    &TrackPublication::Remote(publication),
                    participant.identity().as_str(),
                    false,
                );
                self.upsert_track(track, ARGON_VOICE_EVENT_TRACK_PUBLISHED);
                if self.deafened {
                    self.apply_deafen();
                }
            }
            RoomEvent::TrackUnpublished { publication, participant } => {
                let identity = participant.identity().as_str().to_owned();
                let sid = publication.sid().as_str().to_owned();
                self.remove_track(&identity, &sid, ARGON_VOICE_EVENT_TRACK_UNPUBLISHED);
            }
            RoomEvent::LocalTrackPublished { publication, participant, .. }
            | RoomEvent::LocalTrackRepublished { publication, participant, .. } => {
                let track = roster::track_state(
                    &TrackPublication::Local(publication),
                    participant.identity().as_str(),
                    true,
                );
                self.upsert_track(track, ARGON_VOICE_EVENT_TRACK_PUBLISHED);
            }
            RoomEvent::LocalTrackUnpublished { publication, participant } => {
                let identity = participant.identity().as_str().to_owned();
                let sid = publication.sid().as_str().to_owned();
                self.remove_track(&identity, &sid, ARGON_VOICE_EVENT_TRACK_UNPUBLISHED);
            }
            RoomEvent::TrackSubscribed { track, publication, participant } => {
                if self.deafened {
                    if let RemoteTrack::Audio(audio) = &track {
                        // Silence it immediately; the unsubscribe is the bandwidth
                        // win but takes a signalling round trip.
                        audio.disable();
                    }
                    self.apply_deafen();
                } else if let RemoteTrack::Audio(audio) = &track {
                    self.attach_remote_audio(publication.sid().as_str(), participant.identity().as_str(), audio);
                }
                let state = roster::track_state(
                    &TrackPublication::Remote(publication),
                    participant.identity().as_str(),
                    false,
                );
                self.upsert_track(state, ARGON_VOICE_EVENT_TRACK_SUBSCRIBED);
            }
            RoomEvent::TrackUnsubscribed { publication, participant, .. } => {
                self.detach_remote_audio(publication.sid().as_str());
                let state = roster::track_state(
                    &TrackPublication::Remote(publication),
                    participant.identity().as_str(),
                    false,
                );
                self.upsert_track(state, ARGON_VOICE_EVENT_TRACK_UNSUBSCRIBED);
            }
            RoomEvent::TrackMuted { participant, publication } => {
                self.track_mute_changed(&participant, &publication, true);
            }
            RoomEvent::TrackUnmuted { participant, publication } => {
                self.track_mute_changed(&participant, &publication, false);
            }

            RoomEvent::ParticipantActive(_) if self.deafened => self.apply_deafen(),
            _ => {}
        }
    }

    fn track_mute_changed(
        &mut self,
        participant: &Participant,
        publication: &TrackPublication,
        muted: bool,
    ) {
        let identity = participant.identity().as_str().to_owned();
        let is_local = matches!(participant, Participant::Local(_));
        let state = roster::track_state(publication, &identity, is_local);
        let kind = if muted { ARGON_VOICE_EVENT_TRACK_MUTED } else { ARGON_VOICE_EVENT_TRACK_UNMUTED };
        self.upsert_track(state, kind);

        // The participant's aggregate mute is derived from its tracks, so it can
        // change as a side effect. Report that separately.
        let updated = self.mutate_participant(&identity, |state| state.refresh_muted());
        if let Some(state) = updated {
            self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_STATE, &state, None);
        }
    }

    // -- roster mirror -----------------------------------------------------

    /// Rebuilds the mirror from the live room and replays it as deltas. Used on
    /// first connect and after a full reconnect, where sids are re-issued.
    fn seed_roster(&mut self) {
        let Some(room) = self.room.as_ref() else { return };

        let mut states = vec![roster::participant_state(&Participant::Local(
            room.local_participant(),
        ))];
        states.extend(
            room.remote_participants()
                .into_values()
                .map(|p| roster::participant_state(&Participant::Remote(p))),
        );

        // Collected before mutating self: the room is borrowed from it.
        let subscribed: Vec<(String, String, RemoteAudioTrack)> = room
            .remote_participants()
            .into_values()
            .flat_map(|participant| {
                let identity = participant.identity().as_str().to_owned();
                participant.track_publications().into_iter().filter_map(move |(sid, publication)| {
                    match publication.track() {
                        Some(RemoteTrack::Audio(audio)) => {
                            Some((sid.to_string(), identity.clone(), audio))
                        }
                        _ => None,
                    }
                })
            })
            .collect();

        // A reconnect re-issues every sid, so the old mixer sources are keyed on
        // names that will never be seen again. Drop them and rebuild from what the
        // room actually holds now.
        self.detach_all_remote_audio();
        if !self.deafened {
            for (sid, identity, track) in &subscribed {
                self.attach_remote_audio(sid, identity, track);
            }
        }

        {
            let mut roster = self.write_roster();
            roster.clear();
            for state in &states {
                roster.participants.insert(state.identity.clone(), state.clone());
            }
        }

        self.speaking.clear();
        self.emit_reset();
        for state in &states {
            self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_JOINED, state, None);
            for track in state.tracks.values() {
                self.emit_participant(ARGON_VOICE_EVENT_TRACK_PUBLISHED, state, Some(track));
            }
        }
    }

    fn reset_roster(&mut self) {
        // The session is over by the time this is called, from every caller. Some
        // of them (the `Disconnected` event, a dropped dispatcher) do not go
        // through `teardown`, so the mixer is released here rather than there.
        self.detach_all_remote_audio();

        let had_content = {
            let mut roster = self.write_roster();
            let had = !roster.participants.is_empty();
            roster.clear();
            had
        };
        self.speaking.clear();
        if had_content {
            self.emit_reset();
        }
    }

    fn upsert_participant(&mut self, state: ParticipantState, kind: i32) {
        {
            let mut roster = self.write_roster();
            // Keep whatever tracks we already knew about: a name-change event
            // carries the participant's current publications, but a JOINED for a
            // participant we have already seen must not lose them either.
            match roster.participants.get_mut(&state.identity) {
                Some(existing) => {
                    let tracks = std::mem::take(&mut existing.tracks);
                    *existing = state.clone();
                    if existing.tracks.is_empty() {
                        existing.tracks = tracks;
                    }
                    existing.refresh_muted();
                }
                None => {
                    roster.participants.insert(state.identity.clone(), state.clone());
                }
            }
        }
        self.emit_participant(kind, &state, None);
    }

    fn remove_participant(&mut self, identity: &str) -> Option<ParticipantState> {
        self.write_roster().participants.remove(identity)
    }

    /// Applies `mutate` to a participant and returns its new state if `mutate`
    /// reported a change.
    fn mutate_participant<F>(&mut self, identity: &str, mutate: F) -> Option<ParticipantState>
    where
        F: FnOnce(&mut ParticipantState) -> bool,
    {
        let mut roster = self.write_roster();
        let state = roster.participants.get_mut(identity)?;
        if mutate(state) {
            Some(state.clone())
        } else {
            None
        }
    }

    fn upsert_track(&mut self, track: TrackState, kind: i32) {
        let owner = {
            let mut roster = self.write_roster();
            let Some(participant) = roster.participants.get_mut(&track.owner_identity) else {
                // A track for someone we have not seen join. The roster is rebuilt
                // on reconnect, so this is transient; drop it rather than invent a
                // participant with no identity details.
                log::debug!(
                    "argon-voice: track {} for unknown participant {}",
                    track.sid,
                    track.owner_identity
                );
                return;
            };
            participant.tracks.insert(track.sid.clone(), track.clone());
            participant.refresh_muted();
            participant.clone()
        };
        self.emit_participant(kind, &owner, Some(&track));
    }

    fn remove_track(&mut self, identity: &str, sid: &str, kind: i32) {
        // Unpublishing without unsubscribing first is legal, so this is not
        // guaranteed to have been detached already. A no-op for local sids.
        self.detach_remote_audio(sid);

        let removed = {
            let mut roster = self.write_roster();
            let Some(participant) = roster.participants.get_mut(identity) else { return };
            let track = participant.tracks.remove(sid);
            participant.refresh_muted();
            track.map(|track| (participant.clone(), track))
        };

        if let Some((owner, track)) = removed {
            self.emit_participant(kind, &owner, Some(&track));
        }
    }

    fn write_roster(&self) -> std::sync::RwLockWriteGuard<'_, Roster> {
        match self.roster.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    // -- actions -----------------------------------------------------------

    async fn apply_microphone(&mut self) {
        let Some(room) = self.room.as_ref() else {
            // Remembered; applied on the next successful connect.
            return;
        };

        if self.mic_enabled {
            if let Some(track) = self.mic_track.as_ref() {
                track.unmute();
                return;
            }

            // A source we feed ourselves, not a device libwebrtc opens. Buffering
            // is off (the trailing 0), which means every frame handed to it must
            // be exactly 10 ms — `audio::pump_capture` is what guarantees that.
            //
            // All three processing options stay off: `AudioRecord` is opened with
            // the VoiceCommunication source, so the device has already applied its
            // own AEC/NS/AGC, and running libwebrtc's on top of that is audibly
            // worse. The echo canceller in particular could not work here anyway —
            // see the note at the end of the README.
            let source = NativeAudioSource::new(
                AudioSourceOptions::default(),
                audio::SAMPLE_RATE,
                audio::CHANNELS,
                0,
            );

            let track = LocalAudioTrack::create_audio_track(
                MIC_TRACK_NAME,
                RtcAudioSource::Native(source.clone()),
            );
            let options = TrackPublishOptions {
                source: TrackSource::Microphone,
                dtx: true,
                red: true,
                ..Default::default()
            };

            match room
                .local_participant()
                .publish_track(LocalTrack::Audio(track.clone()), options)
                .await
            {
                Ok(publication) => {
                    self.mic_sid = Some(publication.sid());
                    self.mic_track = Some(track);
                    self.capture_task = Some(tokio::spawn(audio::pump_capture(
                        Arc::clone(&self.audio),
                        source.clone(),
                    )));
                    self.mic_source = Some(source);
                }
                Err(e) => log::error!("argon-voice: failed to publish microphone: {e}"),
            }
        } else if let Some(track) = self.mic_track.as_ref() {
            // Mute rather than unpublish: it disables the RTC track *and* tells the
            // SFU, so other clients see the mute without a renegotiation.
            track.mute();
        }
    }

    fn stop_capture(&mut self) {
        if let Some(task) = self.capture_task.take() {
            task.abort();
        }
        self.mic_source = None;
    }

    /// Starts draining a subscribed remote audio track into the playout mixer.
    ///
    /// Idempotent by sid: `TrackSubscribed` and the rebuild in `seed_roster` can
    /// both name the same track, and adding it twice would mix it twice.
    fn attach_remote_audio(&mut self, sid: &str, identity: &str, track: &RemoteAudioTrack) {
        if self.remote_audio.contains_key(sid) {
            return;
        }

        let ssrc = self.audio.alloc_ssrc();
        let ring = Arc::new(FrameRing::new(sid.to_owned()));
        self.audio.add_source(ssrc, Arc::clone(&ring));

        let rtc = track.rtc_track();
        let label = sid.to_owned();
        let sink = Arc::clone(&ring);
        let task = tokio::spawn(async move {
            // The sink resamples to whatever we ask for, so every source reaches
            // the mixer already at 48 kHz mono and the mixer never has to convert.
            //
            // The queue behind this stream is unbounded in 0.3.44 — there is no
            // parameter for it — which is why `FrameRing` downstream is bounded
            // and drops. Without that, a paused speaker would grow this forever.
            let mut stream =
                NativeAudioStream::new(rtc, audio::SAMPLE_RATE as i32, audio::CHANNELS as i32);

            while let Some(frame) = stream.next().await {
                sink.push(&frame.data);
            }

            log::debug!("argon-voice: audio stream for {label} ended");
        });

        self.remote_audio.insert(
            sid.to_owned(),
            RemoteAudio {
                ssrc,
                identity: identity.to_owned(),
                identity_c: CString::new(identity).ok(),
                ring: Arc::clone(&ring),
                task,
            },
        );
    }

    fn detach_remote_audio(&mut self, sid: &str) {
        if let Some(entry) = self.remote_audio.remove(sid) {
            entry.task.abort();
            self.audio.remove_source(entry.ssrc);
        }
    }

    fn detach_all_remote_audio(&mut self) {
        for (_, entry) in self.remote_audio.drain() {
            entry.task.abort();
            self.audio.remove_source(entry.ssrc);
        }
    }

    fn apply_deafen(&self) {
        let Some(room) = self.room.as_ref() else { return };
        let subscribed = !self.deafened;
        for participant in room.remote_participants().values() {
            for publication in participant.track_publications().values() {
                if publication.kind() == TrackKind::Audio {
                    publication.set_subscribed(subscribed);
                }
            }
        }
    }

    fn poll_rtt(&self, int_tx: &mpsc::UnboundedSender<Internal>) {
        let Some(room) = self.room.as_ref() else { return };
        let room = Arc::clone(room);
        let generation = self.generation;
        let int_tx = int_tx.clone();
        tokio::spawn(async move {
            let stats = match tokio::time::timeout(RTT_POLL_TIMEOUT, room.get_stats()).await {
                Ok(Ok(stats)) => stats,
                _ => return,
            };
            let rtt_ms = rtt_from_stats(
                stats.publisher_stats.iter().chain(stats.subscriber_stats.iter()),
            )
            .unwrap_or(ARGON_VOICE_RTT_UNKNOWN);
            let _ = int_tx.send(Internal::Rtt { generation, rtt_ms });
        });
    }

    async fn teardown(&mut self) {
        if let (Some(room), Some(sid)) = (self.room.as_ref(), self.mic_sid.as_ref()) {
            if let Err(e) = room.local_participant().unpublish_track(sid).await {
                log::warn!("argon-voice: unpublish failed: {e}");
            }
        }
        self.mic_sid = None;
        self.mic_track = None;
        self.stop_capture();
        self.detach_all_remote_audio();
        self.events = None;
        if let Some(room) = self.room.take() {
            if let Err(e) = room.close().await {
                log::warn!("argon-voice: room close failed: {e}");
            }
        }
    }

    // -- emitting ----------------------------------------------------------

    fn emit_status(&mut self, state: i32, rtt_ms: i32) {
        {
            let mut roster = self.write_roster();
            roster.connection_state = state;
            roster.rtt_ms = rtt_ms;
        }

        if state == self.last_state && rtt_ms == self.last_rtt {
            return;
        }
        self.last_state = state;
        self.last_rtt = rtt_ms;
        self.cb.status(state, rtt_ms);
    }

    /// Reports how loud everyone is, measured from their decoded audio.
    ///
    /// Not from `ActiveSpeakersChanged`. That list is the SFU's opinion, formed on the server and
    /// delivered over the signalling channel: it arrives a few times a second, lags the voice
    /// visibly, and only names someone once the server has decided they count as a speaker. The
    /// samples that answer the same question are already in this process, in each track's
    /// [`FrameRing`], so they are measured there and read here.
    ///
    /// The local microphone is deliberately absent: it is measured on the capture thread and
    /// published separately, which is both lower latency and the only path that still works while
    /// the track is muted.
    fn publish_levels(&mut self) {
        // Whoever started or stopped speaking this tick, and the levels worth reporting. Both are
        // built inside the borrow below and applied after it, because applying them needs `&mut
        // self` while the identities they name are still owned by `remote_audio`.
        let mut transitions: Vec<(String, bool, f32)> = Vec::new();
        let mut payload: Vec<ArgonVoiceLevel> = Vec::new();
        let mut report = false;

        {
            // Borrowed from `remote_audio`, not copied out of it. A tick where nobody's level moved
            // is the common case by far — a room is silent most of the time — and it should cost a
            // scan and nothing else. Cloning identities here would have meant a string allocation
            // per participant twenty times a second, for a set of strings that never changes.
            let mut entries: Vec<(&str, &CStr, f32)> =
                Vec::with_capacity(self.remote_audio.len());
            let mut talking: Vec<&str> = Vec::new();

            for audio in self.remote_audio.values() {
                // Told before it is read: the tick is what decays a track that has stopped
                // delivering frames, and what turns its level into a speaking decision.
                audio.ring.tick();

                let Some(identity_c) = audio.identity_c.as_deref() else { continue };
                let level = audio.ring.level();

                if audio.ring.speaking() && !talking.contains(&audio.identity.as_str()) {
                    talking.push(audio.identity.as_str());
                }

                // Merge per participant rather than per track: someone sharing a screen with audio
                // has two, and the meter is about the person.
                match entries.iter_mut().find(|(identity, _, _)| *identity == audio.identity) {
                    Some((_, _, loudest)) if level > *loudest => *loudest = level,
                    Some(_) => {}
                    None => entries.push((audio.identity.as_str(), identity_c, level)),
                }
            }

            // Only the transitions are copied out, and only when there are any: someone starting or
            // stopping happens a few times a minute, not twenty times a second.
            for (identity, _, level) in &entries {
                let speaks = talking.contains(identity);
                if speaks != self.speaking.contains(*identity) {
                    transitions.push(((*identity).to_owned(), speaks, *level));
                }
            }

            // Nothing moved enough to be worth a callback and a dictionary allocation on the far
            // side. Checked after the transitions, not before: a hold expiring on a track that was
            // already silent stops the ring without moving the meter at all.
            let unchanged = entries.len() == self.last_levels.len()
                && entries.iter().all(|(identity, _, level)| {
                    self.last_levels
                        .get(*identity)
                        .is_some_and(|previous| (previous - level).abs() < LEVEL_EPSILON)
                });

            if !unchanged {
                report = true;

                // Overwrite the values in place while the same people are in the room. Rebuilding
                // the map would allocate a key per participant on every report, and the keys only
                // change when somebody joins or leaves.
                if entries.len() == self.last_levels.len()
                    && entries.iter().all(|(id, _, _)| self.last_levels.contains_key(*id))
                {
                    for (identity, _, level) in &entries {
                        if let Some(slot) = self.last_levels.get_mut(*identity) {
                            *slot = *level;
                        }
                    }
                } else {
                    self.last_levels.clear();
                    for (identity, _, level) in &entries {
                        self.last_levels.insert((*identity).to_owned(), *level);
                    }
                }

                // The identities handed to the ABI are owned by `remote_audio`, which outlives this
                // call — `emit_levels` takes `&self`, so no track can be detached while the callback
                // is running. That is the lifetime the ABI documents: valid for its duration.
                payload.extend(entries.iter().map(|(_, identity, level)| ArgonVoiceLevel {
                    identity: identity.as_ptr(),
                    level: *level,
                }));
            }
        }

        for (identity, speaking, level) in transitions {
            if speaking {
                self.speaking.insert(identity.clone());
            } else {
                self.speaking.remove(&identity);
            }

            let updated = self.mutate_participant(&identity, |state| {
                state.is_speaking = speaking;
                state.audio_level = level;
                true
            });

            if let Some(state) = updated {
                self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_STATE, &state, None);
            }
        }

        if report {
            self.emit_levels(&payload);
        }
    }

    /// Keeps the local participant's speaking flag in step with the SFU.
    ///
    /// Only the local one. Everybody else is decided from their decoded audio in `publish_levels`,
    /// which is both faster and honest about what it knows; this list crosses the network to say
    /// something the samples already in this process could answer, and arrives late enough that the
    /// difference shows on screen.
    ///
    /// The local participant is the exception because its audio never reaches a `FrameRing` — it
    /// goes out, not in. Its level is measured on the capture side and published separately, but
    /// that path does not touch the roster, so the flag on your own tile still comes from here.
    fn publish_speaking(&mut self, speakers: &[Participant]) {
        let Some(local) = self.room.as_ref().map(|room| room.local_participant()) else { return };
        let identity = local.identity().as_str().to_owned();

        let speaking = speakers.iter().any(|p| p.identity() == local.identity());

        if speaking == self.speaking.contains(&identity) {
            return;
        }

        if speaking {
            self.speaking.insert(identity.clone());
        } else {
            self.speaking.remove(&identity);
        }

        let level = speakers
            .iter()
            .find(|p| p.identity() == local.identity())
            .map(|p| p.audio_level().clamp(0.0, 1.0))
            .unwrap_or(0.0);

        let updated = self.mutate_participant(&identity, |state| {
            state.is_speaking = speaking;
            state.audio_level = level;
            true
        });

        if let Some(state) = updated {
            self.emit_participant(ARGON_VOICE_EVENT_PARTICIPANT_STATE, &state, None);
        }
    }

    fn emit_levels(&self, entries: &[ArgonVoiceLevel]) {
        self.cb.levels(entries);
    }

    fn emit_reset(&self) {
        if !self.cb.wants_room_events() {
            return;
        }
        let mut arena = Arena::with_capacity(8);
        let empty = ParticipantState::default();
        let event = ArgonVoiceRoomEvent {
            kind: ARGON_VOICE_EVENT_ROOM_RESET,
            participant: arena.participant(&empty),
            track: arena.empty_track(),
            has_track: false,
        };
        self.cb.room_event(&event);
    }

    /// Builds one room event. The arena — and therefore every string the callback
    /// can see — is dropped as this function returns, which is rule A.
    fn emit_participant(&self, kind: i32, state: &ParticipantState, track: Option<&TrackState>) {
        if !self.cb.wants_room_events() {
            return;
        }

        let mut arena = Arena::with_capacity(8);
        let participant = arena.participant(state);
        let (track, has_track) = match track {
            Some(track) => (arena.track(track), true),
            None => (arena.empty_track(), false),
        };

        let event = ArgonVoiceRoomEvent { kind, participant, track, has_track };
        self.cb.room_event(&event);
    }
}

/// Smallest positive `currentRoundTripTime` across the ICE candidate pairs,
/// preferring nominated pairs. Returned in whole milliseconds.
fn rtt_from_stats<'a, I>(stats: I) -> Option<i32>
where
    I: Iterator<Item = &'a RtcStats>,
{
    let mut nominated: Option<f64> = None;
    let mut any: Option<f64> = None;

    for stat in stats {
        let RtcStats::CandidatePair(pair) = stat else { continue };
        let rtt = pair.candidate_pair.current_round_trip_time;
        if rtt <= 0.0 {
            continue;
        }
        let slot = if pair.candidate_pair.nominated { &mut nominated } else { &mut any };
        *slot = Some(slot.map_or(rtt, |current: f64| current.min(rtt)));
    }

    nominated.or(any).map(|seconds| (seconds * 1000.0).round().clamp(0.0, i32::MAX as f64) as i32)
}
