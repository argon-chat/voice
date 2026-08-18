# `native/` — the LiveKit media plane

A thin Rust facade over the [LiveKit Rust SDK](https://github.com/livekit/rust-sdks),
exposing a flat C ABI, plus generated C# bindings and an `IVoiceEngine`
implementation on top of them.

```
native/
├── Cargo.toml               workspace root
├── argon-voice/             the cdylib
│   ├── src/ffi.rs           THE ABI. Read this first — contract + string ownership.
│   ├── src/engine.rs        actor that owns the livekit::Room and the roster mirror
│   ├── src/roster.rs        plain-data room model
│   ├── src/snapshot.rs      string arenas + the owned snapshot allocation
│   ├── src/platform.rs      Android JavaVM/Context bootstrap for libwebrtc
│   ├── src/logging.rs       optional logcat bridge
│   └── build.rs             csbindgen codegen + libwebrtc JNI symbol export
├── csharp/
│   ├── ArgonVoiceNative.g.cs    GENERATED — do not edit, committed on purpose
│   ├── ArgonVoiceInterop.cs     ABI constants (csbindgen does not emit consts)
│   ├── IVoiceEngineExtended.cs  proposed additive interface + room model types
│   └── LiveKitVoiceEngine.cs    the implementation, R3-based
├── build-android.ps1 / .sh  cargo-ndk wrappers
└── dist/                    build output (gitignored)
```

## Status: what actually works

| | |
|---|---|
| Rust crate type-checks and is clippy-clean (host, both TLS features) | **yes, verified** |
| `.so` builds and links for `aarch64-linux-android` and `x86_64-linux-android` | **yes, verified** |
| All 15 `argon_voice_*` symbols exported | **yes, verified with `llvm-nm -D`** |
| libwebrtc's 222 `Java_livekit_org_webrtc_*` JNI symbols exported | **yes, after fixing a real bug** — see below |
| 16 KB page alignment (Android 15+) | **yes, verified with `llvm-readelf -l`** |
| C# compiles for `net10.0` and `net10.0-android` against R3 1.3.1 | **yes, verified** |
| csbindgen generation from `build.rs` | **yes, verified** |
| Connects to a live SFU from the app | **yes** — `rts.argon.gl`, RTT 18–57 ms |
| Microphone reaches the SFU | **yes** — the room reports the participant `ACTIVE` with an unmuted `AUDIO`/`MICROPHONE` track |
| Remote audio reaches the speaker | **not confirmed by ear.** The path is wired and the rings never overflow, but an emulator has neither microphone nor speaker. `audio.rs` logs `receiving audio from <sid>` on the first decoded frame of each track — that is the thing to look for on a device. |
| Focus loss and headset routing | **written, not exercised** — both need a real phone |

The first ICE attempt on the emulator reliably times out (`wait_pc_connection timed
out`) and the retry succeeds about fifteen seconds later. That is the emulator's
network, not this code; on a device it connects on the first attempt.

### The JNI symbol bug (found, fixed, verified)

The first build produced a `.so` with **zero** `Java_livekit_org_webrtc_*` dynamic
symbols. That would have been an `UnsatisfiedLinkError` the first time libwebrtc's
Android audio device module touched its Java half — a room that connects, reports
excellent RTT, and carries no audio in either direction.

Cause: `webrtc-sys`'s build script emits `cargo:rustc-link-arg=-Wl,--undefined=…`
and `-Wl,--version-script=…` to force those symbols in and export them. Cargo
applies `rustc-link-arg` **only to the package that emits it**. `webrtc-sys` is an
rlib and never links anything, so by the time our cdylib is produced the arguments
are gone — and rustc's own cdylib version script (`{ global: <#[no_mangle] syms>;
local: *; }`) hides everything it does not know about.

Fix: `argon-voice/build.rs` takes `webrtc-sys-build` as a build-dependency and calls
`configure_jni_symbols()` itself, so the arguments are emitted from the package that
actually links. Note it must gate on `CARGO_CFG_TARGET_OS`, not
`#[cfg(target_os = …)]` — a build script is compiled for the host.

Verified after the fix:

```
=== arm64-v8a  26870080 bytes ===          === x86_64  29994904 bytes ===
  argon_voice_* exported : 15                argon_voice_* exported : 15
  Java_livekit_org_webrtc: 222               Java_livekit_org_webrtc: 222
  JNI_OnLoad exported    : 1                 JNI_OnLoad exported    : 1
```

Re-run that check after any change to the release profile, the linker flags or the
`livekit` version:

```bash
"$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/windows-x86_64/bin/llvm-nm" \
    -D --defined-only dist/arm64-v8a/libargon_voice.so | grep -c Java_livekit_org_webrtc
```

A zero there is a silent-audio bug, not a warning.

## Why not `livekit-ffi`

`livekit-ffi` is the protobuf-over-FFI layer LiveKit ships for its own bindings. It
carries a global callback dispatcher, its own handle registry, and a protobuf schema
an order of magnitude larger than this interface — and it has already been tried in
this app and crashed the host process. This crate depends on the `livekit` crate
directly: ~1200 lines of Rust against a public Rust API, one owner thread, no global
state beyond libwebrtc's own.

**Pinned version: `livekit = "=0.8.2"`**, which pulls `libwebrtc 0.3.44` /
`webrtc-sys 0.3.41` and the prebuilt libwebrtc tagged `webrtc-51ef663`. The pin is
exact on purpose: libwebrtc's prebuilt binaries are tied to the crate version, so a
minor bump means a fresh ~150 MB download and possibly a different Android ADM.
`webrtc-sys-build` is pinned to `=0.3.18` to match.

## The ABI (version 3)

Full docs live in `argon-voice/src/ffi.rs`.

```c
uint32_t argon_voice_abi_version(void);                    // == 3
int32_t  argon_voice_init_logging(int32_t level);          // 0..5, optional
int32_t  argon_voice_android_init(void* jni_env, void* context);   // Android: call first

ArgonVoiceHandle* argon_voice_create(
    void (*status_cb)(void* ud, int32_t state, int32_t rtt_ms),
    void (*levels_cb)(void* ud, const ArgonVoiceLevel* levels, uint32_t count),
    void (*room_event_cb)(void* ud, const ArgonVoiceRoomEvent* event),  // nullable
    void* user_data,
    int32_t* out_error);

int32_t argon_voice_connect(ArgonVoiceHandle*, const char* url, const char* token);
int32_t argon_voice_disconnect(ArgonVoiceHandle*);
int32_t argon_voice_set_microphone(ArgonVoiceHandle*, bool enabled);
int32_t argon_voice_set_deafened(ArgonVoiceHandle*, bool deafened);

// Audio I/O belongs to the caller — this library opens no devices. Both are
// non-blocking and safe on a real-time audio thread. See "Our own audio I/O".
uint32_t argon_voice_audio_sample_rate(void);              // 48000
uint32_t argon_voice_audio_channels(void);                 // 1
int32_t  argon_voice_push_capture(ArgonVoiceHandle*, const int16_t* samples,
             uint32_t samples_per_channel, uint32_t sample_rate, uint32_t channels);
int32_t  argon_voice_pull_playout(ArgonVoiceHandle*, int16_t* samples,
             uint32_t samples_per_channel, uint32_t sample_rate, uint32_t channels);

ArgonVoiceSnapshot* argon_voice_snapshot(ArgonVoiceHandle*);   // owned, may be NULL
void argon_voice_snapshot_free(ArgonVoiceSnapshot*);

void argon_voice_destroy(ArgonVoiceHandle*);                   // joins; blocks
```

```c
typedef struct { const char* identity; float level; } ArgonVoiceLevel;

typedef struct {
    const char* identity;   // LiveKit identity, verbatim — NOT parsed as a Guid
    const char* sid;
    const char* name;
    const char* metadata;
    bool  is_local, is_speaking, is_muted;
    int32_t connection_quality;   // 0 lost, 1 poor, 2 good, 3 excellent
    float audio_level;
} ArgonVoiceParticipant;

typedef struct {
    const char* sid;
    const char* name;
    const char* owner_identity;
    int32_t kind;     // 0 unknown, 1 audio, 2 video
    int32_t source;   // 0 unknown, 1 camera, 2 microphone, 3 screenshare, 4 screenshare-audio
    bool muted, subscribed, is_local;
} ArgonVoiceTrack;

typedef struct {
    int32_t kind;                       // ARGON_VOICE_EVENT_*
    ArgonVoiceParticipant participant;  // always populated
    ArgonVoiceTrack track;
    bool has_track;                     // false => ignore `track`
} ArgonVoiceRoomEvent;

typedef struct {
    const ArgonVoiceParticipant* participants;  uint32_t participant_count;
    const ArgonVoiceTrack*       tracks;        uint32_t track_count;  // flattened
    int32_t connection_state;
    int32_t rtt_ms;
} ArgonVoiceSnapshot;
```

Result codes: `0` OK, `-1` bad handle, `-2` bad argument, `-3` panic caught,
`-4` runtime start failed, `-5` engine closed, `-6` Android platform init failed.
States: `0` Disconnected, `1` Connecting, `2` Connected, `3` Reconnecting, `4` Failed.
`rtt_ms` is `-1` while unknown.

Event kinds: `0` RoomReset, `1` ParticipantJoined, `2` ParticipantLeft,
`3` ParticipantUpdated (name/metadata/attributes/permissions), `4` ParticipantState
(speaking / aggregate mute / connection quality), `5` TrackPublished,
`6` TrackUnpublished, `7` TrackSubscribed, `8` TrackUnsubscribed, `9` TrackMuted,
`10` TrackUnmuted.

### What changed in v2, and why

v1 exposed only status and levels, on the argument that the Argon server's event
stream is authoritative on room membership and two sources of truth for the same
facts is a bug factory. That was overruled by the project owner: server events are
not always convenient to trust, and existing client code is coupled to LiveKit's
model directly.

So both views now exist and the consumer picks. The stance that survived: **when the
server and LiveKit disagree about who is in the room, the server is right.** This
ABI reports what the media plane happens to believe, which is a different and
occasionally useful thing.

`argon_voice_create` gained a parameter, so v2 is a hard break — there is no v1
compatibility path, and the C# constructor asserts the version.

Two modelling notes:

* **Screenshare is a track *source*, not a kind.** A shared screen is a video track
  with source `SCREENSHARE`; its audio is a separate audio track with source
  `SCREENSHARE_AUDIO`. `(kind, source)` together are the classification. Collapsing
  them into one enum would have lost the distinction between "camera off" and
  "stopped sharing".
* **`is_muted` on a participant is derived**, because LiveKit has no
  participant-level mute. It means "nothing this participant publishes can currently
  be heard": every audio publication muted, or none published at all.

### Identity mapping

LiveKit identifies participants by string; Argon identifies users by `Guid`. The
server issues the join token, so **participant identity is the user id in canonical
36-character `Guid` form**.

Rust never interprets it — the identity crosses the boundary verbatim as UTF-8.
Then the two surfaces differ deliberately:

* `Levels` is keyed by `Guid` and **drops** identities that do not parse. It feeds
  speaking indicators next to app users; an entry with no user to attach to is
  useless there.
* `Room` / `RoomEvents` keep the raw string and expose `VoiceParticipant.UserId` as
  a nullable parsed form. LiveKit agents, SIP callers and egress workers have
  legitimately non-Guid identities, and the whole point of exposing LiveKit's view
  is to see what it actually sees.

### Threading model

* The three callbacks fire on **tokio worker threads owned by the library**, never
  on the caller's thread, and may run concurrently with any other `argon_voice_*`
  call.
* All `argon_voice_*` functions are safe to call from any thread, concurrently, on
  the same handle. The mutating ones post to an unbounded channel and return; a
  single actor thread owns the `livekit::Room`, which is why there is no
  `Mutex<Room>` anywhere. `argon_voice_snapshot` takes a short read lock on a
  plain-data mirror and never touches the SDK.
* `argon_voice_destroy` is the exception: it blocks until the engine thread has
  joined. Once it returns, no callback is running and none will start — that is what
  makes it safe to free the managed `GCHandle` afterwards. **Never call it from
  inside a callback** (self-join deadlock). Snapshots taken earlier stay valid; they
  own their memory.
* Callbacks must not call back into `argon_voice_*`. The engine never holds the
  roster lock while invoking one, so a re-entrant `argon_voice_snapshot` would not
  currently deadlock — but that is an implementation detail, not a promise.
* No panic crosses the boundary. Every entry point is wrapped in `catch_unwind` and
  turns a panic into `-3`. This is why the release profile pins `panic = "unwind"`;
  `panic = "abort"` would make any Rust panic kill the app.

On the C# side, `LiveKitVoiceEngine`'s `[UnmanagedCallersOnly]` statics do the
minimum on the tokio thread — copy the payload out of native memory, because it dies
at return — and drop the result into an unbounded `Channel` created with
`AllowSynchronousContinuations = false` (without that, the pump could resume inline
on the tokio thread, defeating the whole design). A single pump task drains it on
the thread pool and is the only writer of the four observables and of the roster
dictionaries. **Subscribers therefore observe on a thread-pool thread** — use R3's
`ObserveOnCurrentSynchronizationContext()` or the MAUI dispatcher before touching UI.

### String ownership

Exactly two rules, and they never overlap.

**Rule A — anything reached from a callback argument is borrowed.** Every
`const char*` inside `ArgonVoiceLevel`, `ArgonVoiceParticipant`, `ArgonVoiceTrack`
and `ArgonVoiceRoomEvent`, and the arrays themselves, are valid *only for the
duration of that callback invocation*. Copy before returning; do not free.

**Rule B — a snapshot is owned by the library and freed by one explicit call.**
`argon_voice_snapshot` returns a single allocation; every array and string reachable
from it lives until `argon_voice_snapshot_free` is called with that exact pointer,
exactly once. Never free anything inside it individually, never mix it with rule A.

Caller-sized buffers were considered and rejected for the snapshot: its shape is
N participants × M tracks × K strings, so a fill-my-buffer API would need either a
two-pass size query or a serialisation format — both with more ways to get subtly
wrong than "one pointer, one free". Internally rule B is a `#[repr(C)]` box whose
first field is the header the caller sees, so the returned pointer round-trips back
to a `Box` for the free.

### Behavioural notes

* **Microphone.** The first `set_microphone(true)` acquires `PlatformAudio` (the
  Android ADM), creates a device-backed `LocalAudioTrack` and publishes it with
  `TrackSource::Microphone`, DTX and RED on. Later toggles mute/unmute the existing
  publication rather than republishing, so the SFU and other clients see a mute
  rather than a renegotiation. The desired state is remembered while disconnected
  and re-applied on the next successful connect.
* **Deafen** unsubscribes from every remote audio publication rather than muting
  playback, so it also stops the downstream bandwidth. Speaking levels keep arriving
  while deafened because they come over signalling, not the media path. Re-applied
  on `TrackPublished`, `TrackSubscribed`, `ParticipantActive` and after a full
  reconnect, since `auto_subscribe` grabs new tracks.
* **RTT** is polled every 2 s from `Room::get_stats()`, taking the smallest positive
  `currentRoundTripTime` across ICE candidate pairs, preferring nominated ones. It
  is a transport RTT, not a mouth-to-ear figure.
* **Levels** are emitted on LiveKit's `ActiveSpeakersChanged`, deduplicated by
  identity keeping the loudest. An empty array means nobody is speaking. The local
  participant is included when speaking.
* **Speaking transitions** are reported as `PARTICIPANT_STATE` events only when a
  participant's speaking flag actually flips. Emitting on every speaker update would
  be several events per second per talker; the level stream is the high-frequency
  path.
* **Reconnect rebuilds the roster.** A full reconnect re-issues participant and
  track sids, so the mirror is dropped and replayed: `ROOM_RESET`, then
  `PARTICIPANT_JOINED` + `TRACK_PUBLISHED` for everyone. Consumers must handle
  `ROOM_RESET` by clearing, or they will accumulate ghosts.
* `connect` while already connected replaces the session. A stale result from a
  superseded attempt is discarded by generation counter, so fast
  connect/disconnect/connect cannot leave a zombie room.

## Toolchain

| Tool | Status |
|---|---|
| `cargo` / `rustc` 1.95.0 | present |
| rustup targets `aarch64-linux-android`, `x86_64-linux-android` | installed |
| `cargo-ndk` 4.1.2 | present |
| Android NDK 28.2.13676358 | present at `C:\Program Files (x86)\Android\android-sdk\ndk\28.2.13676358` |

`ANDROID_NDK_HOME` is **not** set in the environment, and `webrtc-sys` only probes
`%LOCALAPPDATA%\Android\sdk\ndk\<version>` on Windows — which is not where this SDK
lives. So every build must export it:

```powershell
$env:ANDROID_NDK_HOME = "C:\Program Files (x86)\Android\android-sdk\ndk\28.2.13676358"
```

The build scripts fail with that instruction rather than producing a confusing
`clang: 'assert.h' file not found` from `ring`, which is what the missing sysroot
looks like from the outside.

## Building

```powershell
$env:ANDROID_NDK_HOME = "C:\Program Files (x86)\Android\android-sdk\ndk\28.2.13676358"
./build-android.ps1                                   # arm64-v8a + x86_64, release
./build-android.ps1 -Abi arm64-v8a -Configuration Debug
```

```bash
export ANDROID_NDK_HOME=/c/Program\ Files\ \(x86\)/Android/android-sdk/ndk/28.2.13676358
./build-android.sh
ABIS="arm64-v8a" PROFILE=debug ./build-android.sh
```

Or by hand:

```bash
cargo ndk -t arm64-v8a -t x86_64 --platform 26 -o dist build -p argon-voice --release
```

`--platform 26` matches the app's `SupportedOSPlatformVersion`.

Both scripts also copy `libwebrtc.jar` out of `target/` into `dist/`, which is
required in the APK — see the csproj section.

First run downloads a prebuilt libwebrtc per ABI from the `livekit/rust-sdks`
releases (148 MB compressed for `android-arm64`, 150 MB for `android-x64`, tag
`webrtc-51ef663`) and compiles the `webrtc-sys` cxx bridge. Measured here: **about
2 minutes per ABI cold** on this machine, well under the 15–40 minutes originally
guessed; a rebuild of this crate alone plus the link is ~30 s per ABI. The download
is cached under `target/.../scratch-*/livekit_webrtc` keyed on the webrtc tag.

`armeabi-v7a` is deliberately not built — the app's minimum is API 26 and 32-bit ARM
would add another copy of libwebrtc for a vanishing device share. Add it to `-Abi`
if that changes.

### `.so` size — measured

| ABI | bytes | |
|---|---:|---|
| `arm64-v8a` | 26,870,080 | 25.6 MiB |
| `x86_64` | 29,994,904 | 28.6 MiB |
| `libwebrtc.jar` | 520,952 | 0.5 MiB |

Release profile, `opt-level = 2`, thin LTO, `strip = "debuginfo"`. That is ~55 MiB
of native code in a universal APK carrying both ABIs, so **ship per-ABI splits or an
App Bundle** — Play delivers one ABI per device and the user downloads ~26 MB, not
~55 MB.

`opt-level = "z"` was not tried; almost all of the weight is the prebuilt libwebrtc
static library, so the ceiling on what Rust codegen settings can save is low.

### TLS root store

`livekit-api` uses rustls. The crate exposes the choice as a feature because Android
makes it a real decision:

* `tls-native-roots` (default) reads the device CA store. Correct if the SFU sits
  behind a private/internal CA. Has been reported to come up empty on some Android
  14+ images where the roots moved into the Conscrypt APEX.
* `tls-webpki-roots` bundles the Mozilla root set into the `.so`. Immune to that,
  but a private CA will then fail to validate.

```bash
cargo ndk -t arm64-v8a build -p argon-voice --release \
  --no-default-features --features tls-webpki-roots
```

If `connect` fails with a certificate error on device and the URL is fine in a
browser, this is the first thing to flip.

## Wiring into the MAUI project

**Do not let the Rust build be part of the app build.** The `.so` is committed or
produced by CI; the app just references it. Add to
`src/Argon.Mobile/Argon.Mobile.csproj` (not done here — another agent owns that
file):

```xml
<PropertyGroup>
  <!-- LiveKitVoiceEngine uses function pointers and [UnmanagedCallersOnly]. -->
  <AllowUnsafeBlocks>true</AllowUnsafeBlocks>
</PropertyGroup>

<ItemGroup>
  <!-- The engine + generated bindings. Link them rather than copying so the
       csbindgen output has exactly one home. -->
  <Compile Include="..\..\native\csharp\ArgonVoiceNative.g.cs"   Link="Services\Voice\ArgonVoiceNative.g.cs" />
  <Compile Include="..\..\native\csharp\ArgonVoiceInterop.cs"    Link="Services\Voice\ArgonVoiceInterop.cs" />
  <Compile Include="..\..\native\csharp\IVoiceEngineExtended.cs" Link="Services\Voice\IVoiceEngineExtended.cs" />
  <Compile Include="..\..\native\csharp\LiveKitVoiceEngine.cs"   Link="Services\Voice\LiveKitVoiceEngine.cs" />
</ItemGroup>

<ItemGroup>
  <AndroidNativeLibrary Include="..\..\native\dist\arm64-v8a\libargon_voice.so" Abi="arm64-v8a" />
  <AndroidNativeLibrary Include="..\..\native\dist\x86_64\libargon_voice.so"    Abi="x86_64" />

  <!-- REQUIRED. libwebrtc's Android audio device module is half Java
       (livekit.org.webrtc.*). Without this jar in the dex the ADM cannot be
       constructed and you get a connected room with no audio in either direction.
       Bind="false" because nothing in C# ever touches these classes — libwebrtc
       calls them over JNI. -->
  <AndroidLibrary Include="..\..\native\dist\libwebrtc.jar" Bind="false" />
</ItemGroup>
```

Also needed, and easy to miss:

* **R8 will strip the JNI-only Java classes.** Add a `proguard.cfg` with
  `-keep class livekit.org.webrtc.** { *; }` and reference it via
  `<ProguardConfiguration Include="proguard.cfg" />`, or release builds connect and
  stay silent. This is the Java-side twin of the native symbol bug above.
* **ABI coverage.** `$(RuntimeIdentifiers)` decides which ABIs are packaged; an
  `AndroidNativeLibrary` whose `Abi` is not in the list is silently dropped. Keep
  `android-arm64` and `android-x64` in sync with what you build.
* `DllImport("argon_voice")` resolves to `libargon_voice.so` — do not rename the
  output.

Registration:

```csharp
#if ANDROID
builder.Services.AddSingleton<LiveKitVoiceEngine>();
builder.Services.AddSingleton<IVoiceEngine>(sp => sp.GetRequiredService<LiveKitVoiceEngine>());
builder.Services.AddSingleton<IVoiceEngineExtended>(sp => sp.GetRequiredService<LiveKitVoiceEngine>());
#else
builder.Services.AddSingleton<IVoiceEngine, MockVoiceEngine>();
#endif
```

`LiveKitVoiceEngine` implements `IAsyncDisposable`; make sure something actually
disposes it, because `Dispose` is what stops the tokio runtime and releases the
microphone.

## The proposed `IVoiceEngine` change

`native/csharp/IVoiceEngineExtended.cs` is the proposal, in a form that compiles
today: it declares the room model types and

```csharp
public interface IVoiceEngineExtended : IVoiceEngine
{
    Observable<VoiceRoom> Room { get; }
    Observable<VoiceRoomEvent> RoomEvents { get; }
    VoiceRoom Snapshot();
}
```

It is a **sub-interface rather than an edit to `IVoiceEngine`** so that
`MockVoiceEngine` and everything else that only needs the media plane is untouched,
and so nothing in `src/` had to change. `LiveKitVoiceEngine` implements the derived
interface, so consumers that want the roster depend on `IVoiceEngineExtended` and
consumers that only carry audio keep depending on `IVoiceEngine`.

If you would rather have one interface, fold the three members into
`src/Argon.Mobile/Services/IVoiceEngine.cs`, delete the `IVoiceEngineExtended`
declaration from `IVoiceEngineExtended.cs` (keep the types — `VoiceRoom`,
`VoiceRoomEvent`, `VoiceParticipant`, `VoiceTrack` and the three enums — they are
needed either way), and change `LiveKitVoiceEngine`'s base list back to
`IVoiceEngine`. `MockVoiceEngine` would then need three trivial members:

```csharp
private readonly ReactiveProperty<VoiceRoom> _room = new(VoiceRoom.Empty);
private readonly Subject<VoiceRoomEvent> _roomEvents = new();

public Observable<VoiceRoom> Room => _room;
public Observable<VoiceRoomEvent> RoomEvents => _roomEvents;
public VoiceRoom Snapshot() => _room.Value;
```

Nothing in the Rust side depends on which shape you pick.

### Consuming it

`Room` is a `ReactiveProperty`, so it replays the current roster to late
subscribers — that is what makes a screen opened mid-call render immediately.
`RoomEvents` is hot and only delivers transitions; use it when you care about
"X started sharing their screen" rather than "X is sharing their screen".
`Snapshot()` bypasses the pump entirely and is only needed when a value must not be
stale by even one queued event.

Handle `VoiceRoomEventKind.RoomReset` by clearing whatever you built from deltas.
It fires on disconnect and on every full reconnect.

## Regenerating the C# bindings

`build.rs` runs csbindgen on every `cargo build`/`check` when `src/ffi.rs` changes
and writes `csharp/ArgonVoiceNative.g.cs`. That file is **committed** so the MAUI
project builds on a machine with no Rust toolchain. After touching the ABI:

```bash
cargo check -p argon-voice     # regenerates
git add native/csharp/ArgonVoiceNative.g.cs
```

Bump `ARGON_VOICE_ABI_VERSION` in `ffi.rs` **and** `ArgonVoiceAbi.Version` in
`ArgonVoiceInterop.cs` on any breaking change; the constructor asserts they match so
a stale `.so` in the APK fails loudly instead of corrupting memory. csbindgen does
not emit `const`s, which is why `ArgonVoiceInterop.cs` mirrors them by hand — and
why the ABI constants and the C# enums have to be kept aligned by eye.

---

# Android-side work this does **not** do for you

Everything below is real, required for a shippable voice feature, and **entirely
absent** from this crate. The Rust/libwebrtc layer opens `AudioRecord` with
`VOICE_COMMUNICATION` and plays out on the voice-call stream; it does not touch
audio focus, audio mode, routing, services or permissions. None of it has been
verified on a device.

## 1. It is all plain C# — no Java or Kotlin source set needed

An earlier revision of this document claimed that foreground services, audio-focus
listeners and `AudioDeviceCallback` would have to be written in Java or Kotlin,
because C# under .NET 10 / CoreCLR could not subclass `Java.Lang.Object` or
implement a Java interface. **That was wrong and has been disproved.** Verified on a
clean `dotnet new android` project with `UseMonoRuntime=false`, .NET 10.0.5, Debug
with fast deployment, API 36 emulator:

* `class X : Java.Lang.Object, Java.Lang.IRunnable` constructs, and Java calls back
  into it
* handing that instance to `new Java.Lang.Thread(x)` and running it on a Java thread
  works
* `[Service] class Y : Service` starts and `OnStartCommand` fires

The `no Java peer type found` failure the claim was based on was a **stale
fast-deployment typemap** — the same code ran on one deploy and threw on the next
incremental one. A clean rebuild fixes it. If you hit that error while building the
items below, rebuild before you believe it.

So: the foreground service, the audio-focus listener, `AudioDeviceCallback`,
`BroadcastReceiver` and `TelephonyCallback` are all ordinary C#. The only thing that
genuinely could not be done from managed code is libwebrtc's JavaVM/Context
handover, and that is solved on the Rust side by `argon_voice_android_init` taking
`JniEnvironment.EnvironmentPointer` and `Application.Context.Handle` — a plain call
*into* Java, which was never in doubt.

## 2. Audio focus

Nothing requests it. Without it, music keeps playing over the call, and the call
keeps playing over an incoming notification.

* `AudioManager.RequestAudioFocus(AudioFocusRequestClass)` with
  `AudioAttributes` usage `VoiceCommunication`, content type `Speech`, and
  `AudioFocus.GainTransientMayDuck` or `Gain`.
* Abandon it on leave, or the app permanently ducks everything else.
* Handle `AUDIOFOCUS_LOSS` / `LOSS_TRANSIENT` — another app took the mic, or a call
  came in — via `IOnAudioFocusChangeListener` in C#.

## 3. Audio mode and routing

* `AudioManager.Mode = Mode.InCommunication` around the session, restored to
  `Normal` on leave. Without it the platform AEC reference is wrong and echo is
  likely; on many devices playout also lands on the media stream at the wrong volume
  and the hardware volume keys adjust the wrong stream.
* **Earpiece vs speakerphone.** API 31+: `AudioManager.SetCommunicationDevice()` /
  `ClearCommunicationDevice()`. API ≤30: `SpeakerphoneOn`. The app needs a speaker
  toggle; there is no such concept in the ABI, and adding one would be the first
  justified extension.
* **Bluetooth SCO.** API ≤30 needs `StartBluetoothSco()` plus waiting for
  `ACTION_SCO_AUDIO_STATE_UPDATED`; API 31+ uses `SetCommunicationDevice` with a
  `TYPE_BLUETOOTH_SCO` device.
* **Hot-plug.** Wired headset in/out and BT connect/disconnect mid-call must
  re-route — `AudioDeviceCallback`.
* `PlatformAudio` in the Rust SDK does expose recording/playout **device
  enumeration and selection** plus AEC/AGC/NS configuration. It is not currently
  surfaced through the ABI; if routing turns out to be easier there than through
  `AudioManager`, that is where to add it.

## 4. Foreground service

Android kills background microphone capture. A call that survives the app going to
background needs a foreground service.

* `FOREGROUND_SERVICE` permission, plus **`FOREGROUND_SERVICE_MICROPHONE` on
  Android 14 (API 34)+**, and `android:foregroundServiceType="microphone"` on the
  `<service>` element (`[Service(ForegroundServiceType = ForegroundService.TypeMicrophone)]`).
  Without the type, Android 14 throws
  `SecurityException: Starting FGS with type microphone ... requires permissions`.
* The service must be started **while the app is in the foreground**; starting it
  later throws `ForegroundServiceStartNotAllowedException`.
* It needs an ongoing notification, which on Android 13+ needs `POST_NOTIFICATIONS`
  granted.

## 5. Permissions

Manifest:

```xml
<uses-permission android:name="android.permission.INTERNET" />
<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
<uses-permission android:name="android.permission.RECORD_AUDIO" />
<uses-permission android:name="android.permission.MODIFY_AUDIO_SETTINGS" />
<uses-permission android:name="android.permission.BLUETOOTH_CONNECT" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_MICROPHONE" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
```

Runtime prompts, all of which must be granted **before** `set_microphone(true)`:

| Permission | Since | Notes |
|---|---|---|
| `RECORD_AUDIO` | always | Denied ⇒ the ADM opens and produces silence. There is no callback for this; the app must check first. |
| `BLUETOOTH_CONNECT` | API 31 | Needed to enumerate/route to BT headsets. |
| `POST_NOTIFICATIONS` | API 33 | Needed for the foreground-service notification. |

`MODIFY_AUDIO_SETTINGS` is install-time. Android 14+ also has the "restricted while
in use" microphone indicator and per-app mic toggle: capture can be silently muted
by the user at any time.

## 6. Everything else nobody remembers until it bites

* **Silence detection.** With `RECORD_AUDIO` denied, or the OS mic toggle off, the
  session looks perfectly healthy — connected, RTT fine, no errors. Use the local
  participant's own entry in `Levels` (or `VoiceParticipant.IsSpeaking` for the
  local participant) as an "is my mic actually working" probe.
* **Doze / battery optimisation** can suspend the process mid-call without a
  foreground service.
* **Incoming cell call** should mute or leave; `TelephonyCallback` plus
  `READ_PHONE_STATE`.
* **Proximity sensor** screen-off during earpiece calls is a `PowerManager`
  `PROXIMITY_SCREEN_OFF_WAKE_LOCK`.
* **Process death / app restart** while connected: nothing here reconnects
  automatically beyond LiveKit's own ICE reconnect. The app owns rejoining.
* **Network change** (Wi-Fi ⇄ cellular) is handled by LiveKit's reconnect logic and
  surfaces as `Reconnecting` → `Connected`, plus a `ROOM_RESET` and a replayed
  roster. Make sure the UI does not treat `Reconnecting` as a leave, or the roster
  replay as everyone rejoining.
* **App Bundle / per-ABI splits** — see the size table above.
* **16 KB page size — checked, and fine.** Android 15+ devices require 16 KB-aligned
  native libraries. `llvm-readelf -l` reports every `LOAD` segment at align `0x4000`
  in both ABIs, which is what NDK 28's default `-Wl,-z,max-page-size=16384` buys.
  libwebrtc is statically linked into this `.so`, so there is no second binary to
  check. Re-run it if the NDK is ever downgraded:

  ```bash
  llvm-readelf -l dist/arm64-v8a/libargon_voice.so | grep LOAD   # align must be 0x4000
  ```

---

# Our own audio I/O, instead of PlatformAudio

**Status: implemented.** `PlatformAudio` is gone; `src/audio.rs` and
`csharp/AndroidAudioDevice.cs` are what replaced it. Verified against `livekit` 0.8.2,
`libwebrtc` 0.3.44, `webrtc-sys` 0.3.41.

## Why

`PlatformAudio` drives libwebrtc's Android ADM, which is half Java. That ADM is a *worker-thread
object*: `AudioRecordJni` / `AudioTrackJni` cache the `JNIEnv` of the thread that constructs them.
`AdmProxy::AcquirePlatformAdm` creates it lazily on whichever thread calls it — for an embedder,
its own runtime thread — and libwebrtc then drives it from `worker_thread 0`. The process aborts:

```
JNI DETECTED ERROR IN APPLICATION: thread "worker_thread 0" using JNIEnv*
from thread "argon-voice"   in call to GetMethodID
```

Confirmed on device, and confirmed by fixing it: hopping `AcquirePlatformAdm` and the ADM
pass-throughs onto `worker_thread_` in a patched `webrtc-sys` made a real call run
(`AEC=true AGC=true NS=true`, RTT 42→20 ms, survived a publisher failure and reconnected).

That patch was **reverted on purpose**: carrying a forked C++ shim costs 6.5 MB of vendored
third-party source and a re-patch on every bump. There is no pure-Rust workaround — the fix has to
execute on libwebrtc's worker thread, and nothing in livekit's public Rust API can marshal onto it.
So we stop using the Java ADM instead.

## The shape

`RtcAudioSource::Native` is documented as the path for "Synthetic ADM mode (the default)" — this is
the supported alternative, not a workaround. Never constructing `PlatformAudio` is all it takes:
`AdmProxy`'s Android branch creates the Java ADM *only* inside `AcquirePlatformAdm`, so the code
that aborts is now unreachable, and `SyntheticAudioDevice` pumps `NeedMorePlayData` on a 10 ms
repeating task with no JNI anywhere in it.

**Capture — microphone to room** (`audio.rs`, `pump_capture`)

- `NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, /* queue_size_ms */ 0)`.
  Buffering **off**, against the earlier plan: with `0` every frame must be exactly 10 ms, and
  `pump_capture` regroups arbitrary `AudioRecord` chunks into exactly that. Doing it there rather
  than trusting the buffered path keeps the latency floor at one frame and keeps `capture_frame`
  synchronous, since the buffered path awaits a completion callback per chunk.
- `LocalAudioTrack::create_audio_track(MIC_TRACK_NAME, RtcAudioSource::Native(source))`, published
  exactly as before.
- The FFI push arrives synchronously on a C# thread, so it lands in `CaptureQueue` — a
  `Mutex<VecDeque>` plus a `Notify`, not a `tokio::sync::mpsc`, because the producer must not block,
  must not need a runtime handle, and on overflow must drop the **oldest** audio, which a channel
  cannot do from the sending side.
- All three `AudioSourceOptions` stay off. The recorder is opened with the `VoiceCommunication`
  source, so the device has already applied its own AEC/NS/AGC; running libwebrtc's on top is
  audibly worse.

**Playout — room to speaker** (`audio.rs`, `AudioBridge::pull_playout`)

- libwebrtc's own mixer: `livekit::webrtc::native::audio_mixer::AudioMixer`
  (`add_source` / `remove_source(ssrc)` / `mix(num_channels) -> &[i16]`). Do not hand-roll summing.
- One `AudioMixerSource` adapter per subscribed remote audio track, backed by
  `NativeAudioStream::new(track, 48_000, 1)` — the sink resamples to the requested format, so every
  source reaches the mixer already aligned. `add_source` on `TrackSubscribed`, `remove_source` on
  `TrackUnsubscribed`, and the whole set rebuilt in `seed_roster` because a reconnect re-issues
  every sid. (The `queue_size_frames` parameter in the plan does not exist in 0.3.44 — that stream's
  queue is unbounded, which is why `FrameRing` downstream of it is the bounded one.)
- **The adapter's contract is strict.** `get_audio_frame_with_info` asserts the returned frame is
  exactly `target_sample_rate` and exactly 10 ms; a mismatch panics rather than glitches. `FrameRing`
  therefore hands out 10 ms slices or nothing, and returns nothing (→ `Muted`) when short.
- `FrameRing` pre-rolls 30 ms before it starts being mixed and re-arms whenever it runs dry.
  Without that, a track hovering around exactly one frame in hand alternates between audible and
  muted every 10 ms, which is far worse than the latency the pre-roll costs.

## ABI v3

Hard break from v2; the managed constructor already asserts the version, so a stale `.so` fails
loudly.

- `argon_voice_abi_version()` → `3`
- `int32_t argon_voice_push_capture(ArgonVoiceHandle*, const int16_t*, uint32_t
  samples_per_channel, uint32_t sample_rate, uint32_t channels)`
- `int32_t argon_voice_pull_playout(ArgonVoiceHandle*, int16_t*, uint32_t samples_per_channel,
  uint32_t sample_rate, uint32_t channels)`
- `uint32_t argon_voice_audio_sample_rate()` and `argon_voice_audio_channels()`, so the caller
  configures its devices from the library rather than from a constant it might drift from.

### Why playout is a pull, not the callback the plan called for

Both devices block, and each block is a clock. `AudioRecord.read` returns when the microphone has
produced samples; `AudioTrack.write` returns when the speaker has consumed them. Pulling
immediately before each write puts the mixer on the speaker's clock.

A callback driven from a 10 ms timer on the Rust side would be a *third* clock in a system that
already has two, drifting against both — which is exactly how you get a call that sounds fine for
thirty seconds and then starts clicking. There is no timer anywhere in this path.

## The Android half, in C#

All plain C# — see the note above about Java peers under CoreCLR. `csharp/AndroidAudioDevice.cs`,
owned by `LiveKitVoiceEngine`.

- `AudioRecord`, 48 kHz mono, source `VoiceCommunication`, on its own `UrgentAudio` thread →
  `push_capture`. Built with the plain constructor, not `AudioRecord.Builder`: the builder takes its
  format from `AudioFormat.Builder`, whose `SetChannelMask` is bound as taking a `ChannelOut`, and
  the input and output mono constants are different values.
- `AudioTrack`, usage `VoiceCommunication`, content `Speech`, streaming mode, on its own
  `UrgentAudio` thread ← `pull_playout`. Runs for the whole call rather than only while someone
  talks: `pull_playout` returns silence when nobody does, and a track rebuilt between utterances
  clips the start of each one.
- Hardware effects on the record session id: `AcousticEchoCanceler`, `NoiseSuppressor`,
  `AutomaticGainControl`, each independently optional and logged when missing.
- `AudioManager.Mode = InCommunication` and `GainTransientExclusive` focus for the session, both
  restored on the way out.
- **Focus loss closes the devices, not the call.** An incoming phone call takes focus; the room
  stays connected and the devices reopen on `Gain`. The focus *request* is deliberately not
  abandoned while interrupted — abandoning it is how you stop being told focus came back, so the
  call would go silent and stay that way.
- **Routing is re-stated on every device change** via `AudioDeviceCallback`, preferring Bluetooth
  SCO, then wired, then USB, then the earpiece. Android routes `VoiceCommunication` sensibly but
  decides once, and it does not always move an already-open stream when a headset arrives
  mid-call. The loudspeaker is never chosen automatically — that stays an explicit user action.
  API 31+ only: below it there is no way to choose short of the deprecated speakerphone toggle.
- Started and stopped from the **reported connection state**, not from `ConnectAsync` /
  `DisconnectAsync`, so a cancelled dial, a failed one and an SFU that drops us all reach it. Both
  calls are idempotent, so a reconnect leaves the devices open instead of clipping the first second
  after it.
- `_audio.Dispose()` runs **before** `argon_voice_destroy`. Both threads call into the handle every
  10 ms; the other order is a use-after-free at 100 Hz.

Still not done here: nothing routes to the loudspeaker on request — the call bar has a button for
it, but it is not wired to `setCommunicationDevice` yet.

## The cost, stated plainly

libwebrtc's *software* AEC takes its reference signal from the ADM's playout path. Bypassing the
ADM removes that reference, so echo cancellation leans entirely on the Android hardware
`AcousticEchoCanceler`. On devices where it is absent or poor, expect echo — and the fallback is
not "turn the software AEC back on", it is feeding a playout reference back into the pipeline
ourselves. Measure this early on real hardware; the emulator will not tell you anything useful.
