//! Audio I/O, owned by us instead of by libwebrtc.
//!
//! libwebrtc can drive the microphone and the speaker itself through its Android
//! audio device module, and on any other platform that is what you would use. We
//! cannot: that ADM is half Java, it caches the `JNIEnv` of whichever thread
//! constructs it, and libwebrtc then drives it from its own worker thread. For an
//! embedder those are two different threads and the process aborts. See the README
//! for the full diagnosis — it is an upstream bug, not something we can configure
//! around.
//!
//! So we use the other supported mode. Never constructing `PlatformAudio` leaves
//! libwebrtc on its *synthetic* ADM, which pumps the pipeline on a timer and touches
//! no Java at all, and we move the samples ourselves:
//!
//! * **Capture** — C# reads `AudioRecord` and calls `argon_voice_push_capture`. The
//!   samples land in [`CaptureQueue`], and a task hands them to a
//!   [`NativeAudioSource`] in exact 10 ms frames.
//! * **Playout** — C# calls `argon_voice_pull_playout` and writes the result to
//!   `AudioTrack`. Each subscribed remote track feeds a [`FrameRing`]; libwebrtc's
//!   own [`AudioMixer`] sums them.
//!
//! # Why capture pushes and playout pulls
//!
//! Both directions are driven by the device clock, which is the only clock that
//! matters here. `AudioRecord.read` blocks until the microphone has produced
//! samples, so capture arrives as a push. `AudioTrack.write` blocks until the
//! speaker has room for more, so playout is a pull — the write paces the pull, and
//! the pull paces the mixer.
//!
//! A timer on this side would have to be the third clock in a system that already
//! has two, and would drift against both. That is the classic source of a call that
//! sounds fine for thirty seconds and then starts clicking. The recorded plan in the
//! README called for a playout *callback*; it is a pull instead, for this reason.
//!
//! Neither direction is allowed to grow without bound, so both drop rather than
//! queue when the far end stops consuming. Audio that is 200 ms late is not worth
//! having.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::native::audio_mixer::{AudioMixer, AudioMixerSource};
use tokio::sync::Notify;

/// The one format this library speaks, in both directions. libwebrtc's internal
/// pipeline runs at 48 kHz, and every Android device that can record at all can
/// record at 48 kHz, so resampling anywhere in here would be pure loss.
pub const SAMPLE_RATE: u32 = 48_000;
/// Mono. A voice call has nothing to put in a second channel, and the SFU would
/// only have to carry it.
pub const CHANNELS: u32 = 1;
/// 480. Everything WebRTC does internally is in 10 ms units.
pub const SAMPLES_PER_10MS: usize = (SAMPLE_RATE / 100) as usize;

/// 200 ms. Past this the microphone backlog is dropped: if the encoder has stalled
/// for a fifth of a second, the samples waiting behind it are already useless.
const CAPTURE_CAPACITY: usize = SAMPLES_PER_10MS * 20;

/// 200 ms per remote participant, for the same reason in the other direction.
const PLAYOUT_CAPACITY: usize = SAMPLES_PER_10MS * 20;

/// One-pole smoothing per 10 ms frame, matching the web client's 12 ms time constant.
/// See [`FrameRing::measure`].
pub const LEVEL_POLE: f32 = 0.565;

/// Fixed gain on the smoothed peak, as the web client applies. Speech rarely peaks near full
/// scale, so without it a meter spends its life in the bottom fifth.
pub const LEVEL_GAIN: f32 = 1.5;

/// The level at which someone starts counting as speaking, and the lower one at which they stop.
///
/// Two thresholds rather than one. The web client uses a single comparison, and a voice sitting
/// near it toggles the ring on and off several times a second; the gap between these two is what
/// stops that. The open value is the web client's — `level > 5` on its 0..100 scale is `env > 1/30`,
/// which on this gained scale is 0.05, so the same voice trips the indicator on both clients.
const SPEAKING_OPEN: f32 = 0.05;
const SPEAKING_CLOSE: f32 = 0.03;

/// How many host ticks the flag stays up after the level falls away — 6 at 20 Hz, so 300 ms.
///
/// Speech is full of gaps: between words, between syllables, in the stop before a plosive. Without
/// a hold the indicator blinks through every one of them, which reads as a fault rather than as a
/// person talking.
const SPEAKING_HOLD_TICKS: u32 = 6;

/// 30 ms. A remote track has to buffer this much before it starts being mixed, and
/// stops being mixed as soon as it runs dry. Without it, a track that hovers around
/// exactly one frame in hand alternates between audible and muted every 10 ms,
/// which is far more unpleasant than the 30 ms of latency this costs.
const PLAYOUT_PREROLL: usize = SAMPLES_PER_10MS * 3;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in here would have to come from libwebrtc's mixer or from a Vec
    // operation; recovering the data is better than poisoning the whole call.
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Logs the first drop and then every hundredth, so a permanently overloaded device
/// costs one line a second instead of a hundred.
fn note_drop(counter: &AtomicU64, what: &str) {
    let total = counter.fetch_add(1, Ordering::Relaxed) + 1;
    if total == 1 || total % 100 == 0 {
        log::warn!("argon-voice: {what} overflowed, dropped {total} times");
    }
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CaptureState {
    /// One flat ring, not a queue of frames. The obvious shape — `VecDeque<Vec<i16>>` — allocates
    /// a vector per pushed frame, which at 10 ms frames is a hundred allocations a second for the
    /// whole length of every call, to hold data that is copied straight back out again.
    samples: VecDeque<i16>,
}

/// Microphone samples on their way from the platform recorder into LiveKit.
///
/// Pushed to synchronously from whatever thread C# records on, drained
/// asynchronously by the pump task. That asymmetry is why this is a hand-rolled
/// queue and not a `tokio::sync::mpsc`: the producer must never block and never
/// need a runtime handle, and on overflow it must drop the *oldest* audio, which a
/// channel cannot do from the sending side.
struct CaptureQueue {
    state: Mutex<CaptureState>,
    ready: Notify,
    dropped: AtomicU64,
}

impl CaptureQueue {
    fn new() -> Self {
        Self { state: Mutex::new(CaptureState::default()), ready: Notify::new(), dropped: AtomicU64::new(0) }
    }

    fn push(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }

        let overflowed = {
            let mut state = lock(&self.state);
            state.samples.extend(samples.iter().copied());

            if state.samples.len() > CAPTURE_CAPACITY {
                let excess = state.samples.len() - CAPTURE_CAPACITY;
                state.samples.drain(..excess);
                true
            } else {
                false
            }
        };

        if overflowed {
            note_drop(&self.dropped, "capture queue");
        }

        self.ready.notify_one();
    }

    /// Waits until a whole frame is available and moves it into `out`.
    ///
    /// `out` is the caller's buffer, reused across calls, so a settled call allocates nothing on
    /// either side of this queue. Never returns on its own: the pump task is stopped by being
    /// aborted, and this await is its cancellation point.
    async fn take(&self, count: usize, out: &mut Vec<i16>) {
        loop {
            // Registered before the check, so a push that lands in between leaves a
            // permit behind rather than being missed.
            let ready = self.ready.notified();

            // The lock is released before the await — a `std::sync::Mutex` guard held across one
            // would not compile here anyway.
            {
                let mut state = lock(&self.state);

                if state.samples.len() >= count {
                    out.clear();
                    out.extend(state.samples.drain(..count));
                    return;
                }
            }

            ready.await;
        }
    }

    fn clear(&self) {
        lock(&self.state).samples.clear();
    }
}

// ---------------------------------------------------------------------------
// Playout
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RingState {
    samples: VecDeque<i16>,
    /// False until [`PLAYOUT_PREROLL`] has accumulated, and again after a dry spell.
    primed: bool,
}

/// One remote participant's decoded audio, between the LiveKit sink that produces
/// it and the mixer that consumes it.
pub struct FrameRing {
    /// Which track this carries, for logging only.
    label: String,
    state: Mutex<RingState>,
    dropped: AtomicU64,
    /// Cleared once the first frame arrives. "Connected but silent" is the failure
    /// mode of this whole design, and it is indistinguishable from "nobody is
    /// talking" without a line in the log saying audio did start flowing.
    silent: AtomicBool,
    /// Set by every `push`, cleared by every `tick`. See [`FrameRing::tick`].
    fresh: AtomicBool,
    /// Whether this track currently counts as speaking, and how many ticks the flag has left
    /// to live once the level falls away.
    speaking: AtomicBool,
    hold: AtomicU32,
    /// Smoothed peak envelope, as `f32` bits. Ungained — see [`FrameRing::level`].
    ///
    /// Measured here, where the decoded samples already are, rather than taken from the SFU's
    /// active-speaker list. That list crosses the network to say something the audio in this
    /// buffer already knows, and arrives late enough that a meter driven by it lags the voice
    /// visibly. Atomic so the reader never has to wait behind the sink.
    envelope: AtomicU32,
}

impl FrameRing {
    pub fn new(label: String) -> Self {
        Self {
            label,
            state: Mutex::new(RingState::default()),
            dropped: AtomicU64::new(0),
            silent: AtomicBool::new(true),
            fresh: AtomicBool::new(false),
            speaking: AtomicBool::new(false),
            hold: AtomicU32::new(0),
            envelope: AtomicU32::new(0),
        }
    }

    /// The current speaking level, 0..=1.
    ///
    /// The gain is applied here rather than inside the envelope. Folding it in would feed a gained,
    /// clamped value back into the next smoothing step, and the meter would climb to full scale on
    /// any sustained sound and stay there.
    pub fn level(&self) -> f32 {
        (self.envelope() * LEVEL_GAIN).min(1.0)
    }

    /// Whether this track counts as speaking right now.
    ///
    /// Decided here rather than taken from the SFU's active-speaker list, for the same reason the
    /// level is: the samples that answer the question are already in this buffer, and the server's
    /// answer to it arrives late enough to be visible.
    pub fn speaking(&self) -> bool {
        self.speaking.load(Ordering::Relaxed)
    }

    /// Advances the meter by one host tick, with or without audio having arrived.
    ///
    /// The decay is the point. A track that stops delivering frames — muted mid-sentence, paused,
    /// a publisher whose network dropped — leaves the envelope frozen at whatever it last read, so
    /// the meter stays mid-scale and the ring stays lit around someone who is no longer there.
    /// Silence has to be something the meter is told, not merely the absence of being told
    /// anything.
    pub fn tick(&self) {
        if !self.fresh.swap(false, Ordering::Relaxed) {
            let decayed = self.envelope() * (1.0 - LEVEL_POLE);
            self.envelope.store(decayed.to_bits(), Ordering::Relaxed);
        }

        let level = self.level();

        if level > SPEAKING_OPEN {
            self.hold.store(SPEAKING_HOLD_TICKS, Ordering::Relaxed);
            self.speaking.store(true, Ordering::Relaxed);
        } else if level < SPEAKING_CLOSE {
            // Between the two thresholds nothing happens at all: that band is the hysteresis, and
            // the hold only starts running once the level has properly fallen below it.
            match self.hold.load(Ordering::Relaxed) {
                0 => self.speaking.store(false, Ordering::Relaxed),
                remaining => self.hold.store(remaining - 1, Ordering::Relaxed),
            }
        }
    }

    fn envelope(&self) -> f32 {
        f32::from_bits(self.envelope.load(Ordering::Relaxed))
    }

    pub fn push(&self, samples: &[i16]) {
        if self.silent.swap(false, Ordering::Relaxed) {
            log::info!("argon-voice: receiving audio from {}", self.label);
        }

        let overflowed = {
            let mut state = lock(&self.state);
            state.samples.extend(samples.iter().copied());

            if state.samples.len() > PLAYOUT_CAPACITY {
                let excess = state.samples.len() - PLAYOUT_CAPACITY;
                state.samples.drain(..excess);
                true
            } else {
                false
            }
        };

        if overflowed {
            note_drop(&self.dropped, "playout ring");
        }

        self.measure(samples);
    }

    /// Updates the level from one frame, using the same curve as the web client.
    ///
    /// Peak rather than RMS, one pole, then a fixed gain — `packages/audio/worklets/vu-meter-light.js`
    /// does `env = env * 0.8 + peak * 0.2` per 128-sample block and scales by 150. Matching it is
    /// the point: the same voice has to move the same amount on both clients, or the meter becomes
    /// a per-platform opinion.
    ///
    /// The coefficient differs because the block does. The worklet smooths every 128 samples —
    /// 2.7 ms — for a time constant near 12 ms; these frames are 10 ms, so the equivalent pole is
    /// `1 - e^(-10/12)`. Copying 0.2 across would have smoothed four times too slowly.
    ///
    /// An RMS-in-decibels curve was tried first and was wrong for this: with a -60 dBFS floor a
    /// quiet room already reads a third of full scale, so the meter sits high and barely moves when
    /// someone speaks — which looks exactly like a meter that is not working.
    fn measure(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }

        let peak = samples.iter().map(|s| s.unsigned_abs() as f32).fold(0f32, f32::max)
            / i16::MAX as f32;

        let previous = self.envelope();
        let env = previous + (peak - previous) * LEVEL_POLE;

        self.envelope.store(env.to_bits(), Ordering::Relaxed);
        self.fresh.store(true, Ordering::Relaxed);
    }

    /// Exactly `count` samples, or nothing. Nothing means "this participant is
    /// silent right now", which the mixer understands; a short frame would be a
    /// contract violation it asserts on.
    fn take(&self, count: usize) -> Option<Vec<i16>> {
        let mut state = lock(&self.state);

        if !state.primed {
            if state.samples.len() < PLAYOUT_PREROLL {
                return None;
            }
            state.primed = true;
        }

        if state.samples.len() < count {
            // Ran dry: buffer up again before being heard, rather than stuttering.
            state.primed = false;
            return None;
        }

        Some(state.samples.drain(..count).collect())
    }
}

/// Adapts a [`FrameRing`] to libwebrtc's mixer.
struct RingSource {
    ssrc: i32,
    ring: Arc<FrameRing>,
}

impl AudioMixerSource for RingSource {
    fn ssrc(&self) -> i32 {
        self.ssrc
    }

    fn preferred_sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    fn get_audio_frame_with_info(&self, target_sample_rate: u32) -> Option<AudioFrame<'_>> {
        // The mixer picks its output rate from the sources' preferences, so with
        // every source asking for 48 kHz this cannot fire. If it ever did, the
        // wrapper's assert would abort the process — returning None only costs
        // 10 ms of silence.
        if target_sample_rate != SAMPLE_RATE {
            return None;
        }

        Some(AudioFrame {
            data: Cow::Owned(self.ring.take(SAMPLES_PER_10MS)?),
            sample_rate: SAMPLE_RATE,
            num_channels: CHANNELS,
            samples_per_channel: SAMPLES_PER_10MS as u32,
        })
    }
}

struct Playout {
    mixer: AudioMixer,
    /// The tail of the last mix, for callers whose buffer is not a multiple of
    /// 10 ms. `AudioTrack` usually asks for exactly one frame, but nothing in the
    /// ABI promises that.
    pending: Vec<i16>,
    cursor: usize,
}

// ---------------------------------------------------------------------------
// The bridge
// ---------------------------------------------------------------------------

/// Both directions of audio, shared between the FFI entry points and the engine
/// actor. Cheap to clone (it is always held in an `Arc`), and every method is safe
/// to call from any thread.
pub struct AudioBridge {
    capture: CaptureQueue,
    playout: Mutex<Playout>,
    next_ssrc: AtomicI32,
}

impl AudioBridge {
    pub fn new() -> Self {
        Self {
            capture: CaptureQueue::new(),
            playout: Mutex::new(Playout {
                mixer: AudioMixer::new(),
                pending: Vec::with_capacity(SAMPLES_PER_10MS),
                cursor: 0,
            }),
            // The mixer identifies sources by ssrc and nothing else; these never
            // leave this process, so a counter is enough. Starts at 1 because 0
            // reads like "unset" in a log.
            next_ssrc: AtomicI32::new(1),
        }
    }

    // -- capture -----------------------------------------------------------

    /// Accepts microphone samples. Non-blocking, and safe to call before anything
    /// is published — the samples are simply dropped once the queue is full.
    pub fn push_capture(&self, samples: &[i16]) {
        self.capture.push(samples);
    }

    // -- playout -----------------------------------------------------------

    /// Fills `out` with the mix of every subscribed remote track, padding with
    /// silence if there is not enough. Never blocks: an underrun is silence, not a
    /// wait, because the caller is a real-time audio thread.
    pub fn pull_playout(&self, out: &mut [i16]) {
        let mut guard = lock(&self.playout);
        let state = &mut *guard;
        let frame = SAMPLES_PER_10MS * CHANNELS as usize;
        let mut written = 0;

        while written < out.len() {
            if state.cursor == state.pending.len() {
                let mixed = state.mixer.mix(CHANNELS as usize);

                if mixed.len() != frame {
                    // Either there is nothing to mix, or the mixer settled on a
                    // rate we did not ask for. Playing that back at 48 kHz would
                    // be worse than silence.
                    break;
                }

                state.pending.clear();
                state.pending.extend_from_slice(mixed);
                state.cursor = 0;
            }

            let take = (out.len() - written).min(state.pending.len() - state.cursor);
            out[written..written + take]
                .copy_from_slice(&state.pending[state.cursor..state.cursor + take]);
            state.cursor += take;
            written += take;
        }

        out[written..].fill(0);
    }

    /// Reserves an ssrc for a new remote track.
    pub fn alloc_ssrc(&self) -> i32 {
        self.next_ssrc.fetch_add(1, Ordering::Relaxed)
    }

    pub fn add_source(&self, ssrc: i32, ring: Arc<FrameRing>) {
        lock(&self.playout).mixer.add_source(RingSource { ssrc, ring });
    }

    pub fn remove_source(&self, ssrc: i32) {
        lock(&self.playout).mixer.remove_source(ssrc);
    }
}

// ---------------------------------------------------------------------------
// The capture pump
// ---------------------------------------------------------------------------

/// Hands queued microphone audio to LiveKit in exact 10 ms frames, forever.
///
/// Runs as a task for as long as the microphone track is published, and is stopped
/// by aborting it. The repacketising is what lets the ABI accept any chunk size:
/// `AudioRecord` hands out whatever its buffer happens to hold, and the source is
/// created with buffering disabled, which demands exactly 10 ms per frame. Doing
/// the regrouping here rather than in C# keeps that constraint in the one place
/// that knows about it.
pub async fn pump_capture(bridge: Arc<AudioBridge>, source: NativeAudioSource) {
    // Whatever accumulated before the track existed is stale by definition.
    bridge.capture.clear();

    // Allocated once for the life of the track and refilled in place.
    let mut frame: Vec<i16> = Vec::with_capacity(SAMPLES_PER_10MS);
    let failures = AtomicU64::new(0);

    loop {
        bridge.capture.take(SAMPLES_PER_10MS, &mut frame).await;
        capture_frame(&source, &frame, &failures).await;
    }
}

async fn capture_frame(source: &NativeAudioSource, data: &[i16], failures: &AtomicU64) {
    let frame = AudioFrame {
        data: Cow::Borrowed(data),
        sample_rate: SAMPLE_RATE,
        num_channels: CHANNELS,
        samples_per_channel: SAMPLES_PER_10MS as u32,
    };

    if let Err(e) = source.capture_frame(&frame).await {
        let total = failures.fetch_add(1, Ordering::Relaxed) + 1;
        if total == 1 || total % 100 == 0 {
            log::warn!("argon-voice: capture_frame failed ({total} times): {e}");
        }
    }
}
