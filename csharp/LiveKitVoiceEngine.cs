using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Threading.Channels;
using Argon.Mobile.Voice.Interop;
using R3;

namespace Argon.Mobile.Services;

/// <summary>
/// <see cref="IVoiceEngineExtended"/> on top of the LiveKit Rust SDK, via the
/// <c>libargon_voice.so</c> C ABI in <c>native/argon-voice</c>.
///
/// <para><b>Threading.</b> The native library raises its three callbacks on tokio
/// worker threads it owns. Those threads must never run app code: the
/// <see cref="UnmanagedCallersOnlyAttribute"/> statics below do the minimum
/// possible work — copy the payload out of native memory, because the pointers die
/// when the callback returns — and drop it into an unbounded channel. A single
/// pump task drains that channel on the thread pool and is the only place
/// <see cref="Status"/>, <see cref="Levels"/>, <see cref="Room"/> and
/// <see cref="RoomEvents"/> are ever written. Subscribers therefore observe on a
/// thread-pool thread; use R3's <c>ObserveOnCurrentSynchronizationContext()</c> (or
/// MAUI's dispatcher) before touching UI.</para>
///
/// <para><b>Identity.</b> LiveKit identifies participants by string. The Argon
/// server issues the join token, so participant identity is the user id in the
/// canonical 36-character <see cref="Guid"/> form. <see cref="Levels"/> is keyed by
/// <see cref="Guid"/> and silently drops identities that do not parse — SIP callers,
/// agents, egress. <see cref="Room"/> keeps the raw string and offers
/// <see cref="VoiceParticipant.UserId"/> for the parsed form, so nothing is hidden
/// there.</para>
///
/// <para><b>Lifetime.</b> <see cref="DisposeAsync"/> must be called. It stops the
/// native engine first (which joins its thread and guarantees no callback is in
/// flight) and only then releases the <see cref="GCHandle"/> the native side was
/// carrying. Doing it in the other order is a use-after-free.</para>
/// </summary>
public sealed class LiveKitVoiceEngine : IVoiceEngineExtended, IAsyncDisposable, IDisposable
{
    /// <summary>How long <see cref="DisconnectAsync"/> waits for the engine to
    /// confirm before giving up and returning anyway.</summary>
    private static readonly TimeSpan DisconnectTimeout = TimeSpan.FromSeconds(5);

    /// <summary>How long <see cref="Dispose"/> waits for the pump to drain.</summary>
    private static readonly TimeSpan PumpDrainTimeout = TimeSpan.FromSeconds(2);

    private readonly ReactiveProperty<VoiceStatus> _status =
        new(new VoiceStatus(VoiceConnection.Disconnected, -1));

    private readonly ReactiveProperty<IReadOnlyDictionary<Guid, float>> _levels =
        new(new Dictionary<Guid, float>());

    private readonly ReactiveProperty<VoiceRoom> _room = new(VoiceRoom.Empty);

    /// <summary>
    /// The local microphone level. Published straight from the capture thread rather than through
    /// the event pump: it is one float, it is superseded by the next one 50 ms later, and queueing
    /// it behind the room events would add latency to the one signal that is supposed to track a
    /// voice in real time. Consumers marshal to their own thread.
    /// </summary>
    private readonly ReactiveProperty<float> _micLevel = new(0f);

    private readonly Subject<VoiceRoomEvent> _roomEvents = new();

    private readonly Channel<EngineEvent> _events = Channel.CreateUnbounded<EngineEvent>(
        new UnboundedChannelOptions
        {
            SingleReader = true,
            SingleWriter = false,
            // Critical. With synchronous continuations the pump could resume
            // inline on the tokio thread that just wrote, which is precisely the
            // thing this whole class exists to prevent.
            AllowSynchronousContinuations = false,
        });

    // Roster state. Touched only by the pump, which is single-threaded by
    // construction — hence no locking.
    private readonly Dictionary<string, VoiceParticipant> _participants = [];
    private readonly Dictionary<string, Dictionary<string, VoiceTrack>> _participantTracks = [];

    private readonly Task _pump;
    private readonly GCHandle _self;
    private readonly object _gate = new();

#if ANDROID
    private readonly AndroidAudioDevice _audio;
#endif

    private nint _handle;
    private int _disposed;
    private int _subjectsDisposed;
    private TaskCompletionSource? _connectTcs;
    private TaskCompletionSource? _disconnectTcs;

    /// <param name="logLevel">0 = off, 1 = error, 2 = warn, 3 = info, 4 = debug,
    /// 5 = trace. Routes LiveKit's Rust logs to logcat under the tag
    /// <c>argon-voice</c>. Leave at 0 in release builds.</param>
    public unsafe LiveKitVoiceEngine(int logLevel = 0)
    {
        var abi = ArgonVoiceNative.argon_voice_abi_version();
        if (abi != ArgonVoiceAbi.Version)
        {
            throw new InvalidOperationException(
                $"libargon_voice.so speaks ABI {abi} but this build expects " +
                $"{ArgonVoiceAbi.Version}. The .so in the APK is stale.");
        }

        if (logLevel > 0)
        {
            ArgonVoiceNative.argon_voice_init_logging(logLevel);
        }

#if ANDROID
        // libwebrtc's audio device module is half Java and needs the JavaVM plus the
        // application Context before any PeerConnectionFactory exists. JNI_OnLoad is
        // not an option: the CLR resolves DllImport with a plain dlopen, which never
        // invokes it. So hand them over explicitly.
        var platform = ArgonVoiceNative.argon_voice_android_init(
            (void*)Java.Interop.JniEnvironment.EnvironmentPointer,
            (void*)Android.App.Application.Context.Handle);

        if (platform != ArgonVoiceAbi.Ok)
        {
            throw new ArgonVoiceException(platform, "argon_voice_android_init");
        }
#endif

        // A normal (non-pinned) handle: it only has to be a stable token, the
        // native side never dereferences it.
        _self = GCHandle.Alloc(this);
        _pump = Task.Run(PumpAsync);

        var error = ArgonVoiceAbi.Ok;
        var handle = ArgonVoiceNative.argon_voice_create(
            &OnStatusNative,
            &OnLevelsNative,
            &OnRoomEventNative,
            (void*)GCHandle.ToIntPtr(_self),
            &error);

        if (handle is null)
        {
            _self.Free();
            _events.Writer.TryComplete();
            throw new ArgonVoiceException(error, nameof(LiveKitVoiceEngine));
        }

        _handle = (nint)handle;

#if ANDROID
        // The engine carries audio but does not open devices — see AndroidAudioDevice
        // for why. Constructed here so it can hold the handle; it opens nothing until
        // there is a call.
        _audio = new AndroidAudioDevice(_handle, level => _micLevel.Value = level);
#endif
    }

    public Observable<VoiceStatus> Status => _status;

    public Observable<IReadOnlyDictionary<Guid, float>> Levels => _levels;

    public Observable<float> MicLevel => _micLevel;

    public Observable<VoiceRoom> Room => _room;

    public Observable<VoiceRoomEvent> RoomEvents => _roomEvents;

    public async Task ConnectAsync(string url, string token, CancellationToken ct = default)
    {
        ArgumentException.ThrowIfNullOrEmpty(url);
        ArgumentException.ThrowIfNullOrEmpty(token);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);

        var tcs = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (_gate)
        {
            // A second connect supersedes the first; the native side tears the old
            // room down before dialling again.
            _connectTcs?.TrySetCanceled(CancellationToken.None);
            _connectTcs = tcs;
        }

        try
        {
            Check(NativeConnect(url, token), nameof(ConnectAsync));
        }
        catch
        {
            lock (_gate)
            {
                if (ReferenceEquals(_connectTcs, tcs))
                {
                    _connectTcs = null;
                }
            }

            throw;
        }

        // Cancelling the await must also stop the native dial, otherwise the room
        // would come up behind the caller's back.
        await using var registration = ct.Register(
            static state => ((LiveKitVoiceEngine)state!).PostDisconnect(), this);

        await tcs.Task.WaitAsync(ct).ConfigureAwait(false);
    }

    public async Task DisconnectAsync()
    {
        if (Volatile.Read(ref _disposed) != 0)
        {
            return;
        }

        var tcs = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (_gate)
        {
            _connectTcs?.TrySetCanceled(CancellationToken.None);
            _connectTcs = null;
            _disconnectTcs?.TrySetResult();
            _disconnectTcs = tcs;
        }

        var code = NativeDisconnect();
        if (code != ArgonVoiceAbi.Ok)
        {
            lock (_gate)
            {
                if (ReferenceEquals(_disconnectTcs, tcs))
                {
                    _disconnectTcs = null;
                }
            }

            throw new ArgonVoiceException(code, nameof(DisconnectAsync));
        }

        // The engine always reports Disconnected eventually; the timeout only
        // guards against a wedged SFU close so the UI never hangs on leave.
        await tcs.Task
            .WaitAsync(DisconnectTimeout)
            .ConfigureAwait(ConfigureAwaitOptions.SuppressThrowing);
    }

    public Task SetMicrophoneAsync(bool enabled)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        Check(NativeSetMicrophone(enabled), nameof(SetMicrophoneAsync));

#if ANDROID
        // After the engine call, not before: unmuting opens the recorder only once
        // there is a track for its samples to go to, and muting stops publishing
        // before the microphone closes, so no frame is captured with nowhere to go.
        _audio.SetCapturing(enabled);
#endif

        return Task.CompletedTask;
    }

    public Task SetDeafenedAsync(bool deafened)
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        Check(NativeSetDeafened(deafened), nameof(SetDeafenedAsync));
        return Task.CompletedTask;
    }

    public VoiceRoom Snapshot()
    {
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        return NativeSnapshot();
    }

    /// <summary>
    /// Blocks the calling thread while the native engine closes the room and joins
    /// its thread — up to a few seconds. Prefer <see cref="DisposeAsync"/>; never
    /// call this on the UI thread.
    /// </summary>
    public void Dispose()
    {
        DisposeCore();
        _pump.Wait(PumpDrainTimeout);
        DisposeSubjects();
    }

    public async ValueTask DisposeAsync()
    {
        await Task.Run(DisposeCore).ConfigureAwait(false);
        await _pump.ConfigureAwait(ConfigureAwaitOptions.SuppressThrowing);
        DisposeSubjects();
    }

    private void DisposeCore()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }

#if ANDROID
        // 0. Close the devices and join their threads first. Both of them call into
        //    the handle on every frame, and argon_voice_destroy frees it — the
        //    other order is a use-after-free at 100 Hz.
        _audio.Dispose();
#endif

        // 1. Stop the engine. argon_voice_destroy joins the tokio thread, so once
        //    it returns no callback is running and none can start.
        NativeDestroy();

        // 2. Only now may the token the native side was holding be released.
        if (_self.IsAllocated)
        {
            _self.Free();
        }

        // 3. Let the pump drain whatever the callbacks queued, then stop.
        _events.Writer.TryComplete();

        lock (_gate)
        {
            _connectTcs?.TrySetCanceled(CancellationToken.None);
            _connectTcs = null;
            _disconnectTcs?.TrySetResult();
            _disconnectTcs = null;
        }
    }

    /// <summary>
    /// Completes the observables. Only safe once the pump has stopped, since the
    /// pump is their only writer.
    /// </summary>
    private void DisposeSubjects()
    {
        if (Interlocked.Exchange(ref _subjectsDisposed, 1) != 0)
        {
            return;
        }

        _status.Dispose();
        _levels.Dispose();
        _room.Dispose();
        _micLevel.Dispose();
        _roomEvents.Dispose();
    }

    // -----------------------------------------------------------------------
    // Native callbacks. These run on tokio threads.
    // -----------------------------------------------------------------------

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static unsafe void OnStatusNative(void* userData, int state, int rttMs)
    {
        try
        {
            Resolve(userData)?._events.Writer.TryWrite(EngineEvent.ForStatus(state, rttMs));
        }
        catch
        {
            // An exception escaping a reverse P/Invoke stub is undefined behaviour
            // and would take the process down. There is nothing useful to do here.
        }
    }

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static unsafe void OnLevelsNative(void* userData, ArgonVoiceLevel* levels, uint count)
    {
        try
        {
            var engine = Resolve(userData);
            if (engine is null)
            {
                return;
            }

            // `levels` and every identity string it points at are dead the moment
            // this returns, so the copy has to happen here rather than in the pump.
            var map = new Dictionary<Guid, float>((int)count);
            for (uint i = 0; i < count; i++)
            {
                var entry = levels[i];
                var identity = Marshal.PtrToStringUTF8((nint)entry.identity);
                if (identity is null || !Guid.TryParse(identity, out var userId))
                {
                    // Not one of ours (agent, SIP participant, egress).
                    continue;
                }

                map[userId] = Math.Clamp(entry.level, 0f, 1f);
            }

            engine._events.Writer.TryWrite(EngineEvent.ForLevels(map));
        }
        catch
        {
        }
    }

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
    private static unsafe void OnRoomEventNative(void* userData, ArgonVoiceRoomEvent* raw)
    {
        try
        {
            var engine = Resolve(userData);
            if (engine is null || raw is null)
            {
                return;
            }

            // Same rule as the levels callback: every string dies at return.
            var converted = new VoiceRoomEvent(
                (VoiceRoomEventKind)raw->kind,
                ReadParticipant(raw->participant),
                raw->has_track ? ReadTrack(raw->track) : null);

            engine._events.Writer.TryWrite(EngineEvent.ForRoom(converted));
        }
        catch
        {
        }
    }

    private static unsafe LiveKitVoiceEngine? Resolve(void* userData)
    {
        if (userData is null)
        {
            return null;
        }

        var handle = GCHandle.FromIntPtr((nint)userData);
        return handle.IsAllocated ? handle.Target as LiveKitVoiceEngine : null;
    }

    private static unsafe string ReadString(byte* value) =>
        value is null ? string.Empty : Marshal.PtrToStringUTF8((nint)value) ?? string.Empty;

    private static unsafe VoiceParticipant ReadParticipant(ArgonVoiceParticipant value) =>
        new(
            ReadString(value.identity),
            ReadString(value.sid),
            ReadString(value.name),
            ReadString(value.metadata),
            value.is_local,
            value.is_speaking,
            value.is_muted,
            (VoiceQuality)value.connection_quality,
            Math.Clamp(value.audio_level, 0f, 1f));

    private static unsafe VoiceTrack ReadTrack(ArgonVoiceTrack value) =>
        new(
            ReadString(value.sid),
            ReadString(value.name),
            ReadString(value.owner_identity),
            (VoiceTrackKind)value.kind,
            (VoiceTrackSource)value.source,
            value.muted,
            value.subscribed,
            value.is_local);

    // -----------------------------------------------------------------------
    // Pump. The only writer of the observables and of the roster dictionaries.
    // -----------------------------------------------------------------------

    private async Task PumpAsync()
    {
        var reader = _events.Reader;
        while (await reader.WaitToReadAsync().ConfigureAwait(false))
        {
            while (reader.TryRead(out var next))
            {
                try
                {
                    Dispatch(next);
                }
                catch (Exception)
                {
                    // A throwing subscriber must not kill the pump; the next event
                    // still has to get through.
                }
            }
        }
    }

    private void Dispatch(in EngineEvent next)
    {
        if (next.RoomEvent is { } roomEvent)
        {
            ApplyRoomEvent(roomEvent);
            _roomEvents.OnNext(roomEvent);
            return;
        }

        if (next.Levels is not null)
        {
            _levels.Value = next.Levels;
            return;
        }

        var connection = next.State switch
        {
            ArgonVoiceAbi.StateConnecting => VoiceConnection.Connecting,
            ArgonVoiceAbi.StateConnected => VoiceConnection.Connected,
            ArgonVoiceAbi.StateReconnecting => VoiceConnection.Reconnecting,
            ArgonVoiceAbi.StateFailed => VoiceConnection.Failed,
            _ => VoiceConnection.Disconnected,
        };

        var stateChanged = _status.Value.State != connection;
        _status.Value = new VoiceStatus(connection, next.Rtt);

#if ANDROID
        // Driven off the reported state rather than off ConnectAsync/DisconnectAsync,
        // because every way a call can end has to reach it: a cancelled dial, a
        // failed one, an SFU that dropped us. Both calls are idempotent, so a
        // reconnect leaves the devices open, which is what keeps the audio going
        // across one rather than clipping the first second after it.
        if (stateChanged)
        {
            if (connection is VoiceConnection.Disconnected or VoiceConnection.Failed)
            {
                _audio.Stop();
            }
            else
            {
                _audio.Start();
            }
        }
#endif

        // Republish the room on connection changes but not on every RTT tick — RTT
        // belongs to Status, and Room.Rtt is only a convenience copy.
        if (stateChanged)
        {
            PublishRoom();
        }

        switch (connection)
        {
            case VoiceConnection.Connected:
                Complete(ref _connectTcs, static tcs => tcs.TrySetResult());
                break;

            case VoiceConnection.Failed:
                Complete(ref _connectTcs, static tcs => tcs.TrySetException(
                    new VoiceConnectFailedException()));
                Complete(ref _disconnectTcs, static tcs => tcs.TrySetResult());
                _levels.Value = new Dictionary<Guid, float>();
                break;

            case VoiceConnection.Disconnected:
                Complete(ref _disconnectTcs, static tcs => tcs.TrySetResult());
                _levels.Value = new Dictionary<Guid, float>();
                break;
        }
    }

    /// <summary>
    /// Folds one delta into the roster. The engine keeps this consistent with what
    /// subscribers have already seen, which is what makes <see cref="Room"/> usable
    /// without ever calling <see cref="Snapshot"/>.
    /// </summary>
    private void ApplyRoomEvent(VoiceRoomEvent roomEvent)
    {
        var identity = roomEvent.Participant.Identity;

        switch (roomEvent.Kind)
        {
            case VoiceRoomEventKind.RoomReset:
                _participants.Clear();
                _participantTracks.Clear();
                break;

            case VoiceRoomEventKind.ParticipantLeft:
                _participants.Remove(identity);
                _participantTracks.Remove(identity);
                break;

            case VoiceRoomEventKind.TrackUnpublished:
                _participants[identity] = roomEvent.Participant;
                if (roomEvent.Track is { } removed &&
                    _participantTracks.TryGetValue(identity, out var owned))
                {
                    owned.Remove(removed.Sid);
                }

                break;

            default:
                _participants[identity] = roomEvent.Participant;
                if (roomEvent.Track is { } track)
                {
                    if (!_participantTracks.TryGetValue(identity, out var tracks))
                    {
                        tracks = [];
                        _participantTracks[identity] = tracks;
                    }

                    tracks[track.Sid] = track;
                }

                break;
        }

        PublishRoom();
    }

    private void PublishRoom()
    {
        var participants = _participants.Values.ToArray();
        var tracks = _participantTracks.Values.SelectMany(static byId => byId.Values).ToArray();
        _room.Value = new VoiceRoom(participants, tracks, _status.Value.State, _status.Value.Rtt);
    }

    private void Complete(ref TaskCompletionSource? field, Action<TaskCompletionSource> finish)
    {
        TaskCompletionSource? tcs;
        lock (_gate)
        {
            tcs = field;
            field = null;
        }

        if (tcs is not null)
        {
            finish(tcs);
        }
    }

    // -----------------------------------------------------------------------
    // Native call wrappers. Isolated so the async methods above stay outside any
    // unsafe context (C# forbids `await` inside one).
    // -----------------------------------------------------------------------

    private unsafe int NativeConnect(string url, string token)
    {
        var urlPtr = Marshal.StringToCoTaskMemUTF8(url);
        var tokenPtr = Marshal.StringToCoTaskMemUTF8(token);
        try
        {
            return ArgonVoiceNative.argon_voice_connect(Handle(), (byte*)urlPtr, (byte*)tokenPtr);
        }
        finally
        {
            Marshal.FreeCoTaskMem(urlPtr);
            Marshal.FreeCoTaskMem(tokenPtr);
        }
    }

    private unsafe int NativeDisconnect() => ArgonVoiceNative.argon_voice_disconnect(Handle());

    private unsafe int NativeSetMicrophone(bool enabled) =>
        ArgonVoiceNative.argon_voice_set_microphone(Handle(), enabled);

    private unsafe int NativeSetDeafened(bool deafened) =>
        ArgonVoiceNative.argon_voice_set_deafened(Handle(), deafened);

    /// <summary>
    /// Reads and immediately frees a native snapshot. The pointer owns a single
    /// allocation; every array and string inside it dies with the free, so the
    /// managed copy has to be complete before the <c>finally</c> runs.
    /// </summary>
    private unsafe VoiceRoom NativeSnapshot()
    {
        var snapshot = ArgonVoiceNative.argon_voice_snapshot(Handle());
        if (snapshot is null)
        {
            return VoiceRoom.Empty;
        }

        try
        {
            var participants = new VoiceParticipant[snapshot->participant_count];
            for (var i = 0; i < participants.Length; i++)
            {
                participants[i] = ReadParticipant(snapshot->participants[i]);
            }

            var tracks = new VoiceTrack[snapshot->track_count];
            for (var i = 0; i < tracks.Length; i++)
            {
                tracks[i] = ReadTrack(snapshot->tracks[i]);
            }

            var state = snapshot->connection_state switch
            {
                ArgonVoiceAbi.StateConnecting => VoiceConnection.Connecting,
                ArgonVoiceAbi.StateConnected => VoiceConnection.Connected,
                ArgonVoiceAbi.StateReconnecting => VoiceConnection.Reconnecting,
                ArgonVoiceAbi.StateFailed => VoiceConnection.Failed,
                _ => VoiceConnection.Disconnected,
            };

            return new VoiceRoom(participants, tracks, state, snapshot->rtt_ms);
        }
        finally
        {
            ArgonVoiceNative.argon_voice_snapshot_free(snapshot);
        }
    }

    private unsafe void NativeDestroy()
    {
        var handle = Interlocked.Exchange(ref _handle, 0);
        if (handle != 0)
        {
            ArgonVoiceNative.argon_voice_destroy((ArgonVoiceHandle*)handle);
        }
    }

    private unsafe void PostDisconnect()
    {
        var handle = Volatile.Read(ref _handle);
        if (handle != 0)
        {
            ArgonVoiceNative.argon_voice_disconnect((ArgonVoiceHandle*)handle);
        }
    }

    private unsafe ArgonVoiceHandle* Handle()
    {
        var handle = Volatile.Read(ref _handle);
        ObjectDisposedException.ThrowIf(handle == 0, this);
        return (ArgonVoiceHandle*)handle;
    }

    private static void Check(int code, string operation)
    {
        if (code != ArgonVoiceAbi.Ok)
        {
            throw new ArgonVoiceException(code, operation);
        }
    }

    /// <summary>
    /// One item of the funnel. A struct so the callbacks allocate at most the
    /// payload and the channel node.
    /// </summary>
    private readonly struct EngineEvent
    {
        private EngineEvent(
            int state,
            int rtt,
            IReadOnlyDictionary<Guid, float>? levels,
            VoiceRoomEvent? roomEvent)
        {
            State = state;
            Rtt = rtt;
            Levels = levels;
            RoomEvent = roomEvent;
        }

        public int State { get; }

        public int Rtt { get; }

        /// <summary>Non-null iff this is a levels event.</summary>
        public IReadOnlyDictionary<Guid, float>? Levels { get; }

        /// <summary>Non-null iff this is a room-model event.</summary>
        public VoiceRoomEvent? RoomEvent { get; }

        public static EngineEvent ForStatus(int state, int rtt) => new(state, rtt, null, null);

        public static EngineEvent ForLevels(IReadOnlyDictionary<Guid, float> levels) =>
            new(0, 0, levels, null);

        public static EngineEvent ForRoom(VoiceRoomEvent roomEvent) =>
            new(0, 0, null, roomEvent);
    }
}
