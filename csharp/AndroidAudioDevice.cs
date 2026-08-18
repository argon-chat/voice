#if ANDROID
using Android.Media;
using Android.Media.Audiofx;
using Argon.Mobile.Voice.Interop;

namespace Argon.Mobile.Services;

/// <summary>
/// The microphone and the speaker, which on Android belong to us rather than to
/// libwebrtc.
/// </summary>
/// <remarks>
/// <para>libwebrtc can normally open both devices itself. On Android it cannot, at
/// least not from an embedder: its audio device module is half Java, caches the
/// <c>JNIEnv</c> of the thread that constructs it, and is then driven from a
/// different thread, which aborts the process. Not constructing it leaves libwebrtc
/// on its synthetic device module, which touches no Java at all — and makes moving
/// the samples our job. See <c>native/README.md</c> for the diagnosis.</para>
///
/// <para><b>Two threads, both blocking, and that is the point.</b>
/// <see cref="AudioRecord.Read(short[], int, int)"/> returns when the microphone has
/// produced samples and <see cref="AudioTrack.Write(short[], int, int)"/> returns
/// when the speaker has consumed them, so each loop runs at exactly the rate its
/// device runs at. Nothing here is timed, scheduled or polled: introducing a clock
/// of our own is what makes a call sound fine for thirty seconds and then start
/// clicking.</para>
///
/// <para><b>Echo cancellation is the hardware's.</b> The recorder is opened with
/// <see cref="AudioSource.VoiceCommunication"/>, which asks the device for its own
/// voice processing, and the three effects below are enabled on top where the
/// platform exposes them. libwebrtc's software canceller is not an option: it takes
/// its reference from the playout path inside the device module we are bypassing,
/// so it has nothing to subtract.</para>
/// </remarks>
internal sealed class AndroidAudioDevice : IDisposable
{
    /// <summary>10 ms, the unit everything in WebRTC is expressed in.</summary>
    private readonly int _frameSamples;
    private readonly int _sampleRate;
    private readonly int _channels;

    private readonly nint _handle;
    private readonly Action<float>? _onLevel;
    private readonly object _gate = new();

    private AudioManager? _manager;
    private AudioFocusRequestClass? _focus;
    private FocusListener? _listener;
    private RoutingWatcher? _routing;
    private Mode _previousMode = Mode.Normal;

    /// <summary>Set when focus was lost mid-call, so the devices come back when it returns.</summary>
    private bool _interrupted;

    /// <summary>
    /// One-pole smoothing per 10 ms frame, matching the web client's 12 ms time constant, and the
    /// fixed gain it applies to the result. See <see cref="ReportLevel"/>.
    /// </summary>
    private const float LevelPole = 0.565f;
    private const float LevelGain = 1.5f;

    /// <summary>Smoothed peak envelope and the last value published. Capture thread only.</summary>
    private float _envelope;
    private float _reported = -1f;
    private int _levelFrames;

    private AudioTrack? _speaker;
    private Thread? _playoutThread;

    private AudioRecord? _microphone;
    private Thread? _captureThread;
    private AcousticEchoCanceler? _aec;
    private NoiseSuppressor? _ns;
    private AutomaticGainControl? _agc;

    private volatile bool _playing;
    private volatile bool _capturing;

    /// <summary>Whether the microphone is unmuted, which is not the same as open.</summary>
    private bool _micWanted;
    private bool _started;
    private bool _disposed;

    /// <param name="handle">A live <c>argon_voice_create</c> handle. It must outlive
    /// this object, which is why the engine both creates and disposes it.</param>
    /// <param name="onLevel">Receives the microphone level, 0…1, on the capture thread.</param>
    public AndroidAudioDevice(nint handle, Action<float>? onLevel = null)
    {
        _handle = handle;
        _onLevel = onLevel;
        _sampleRate = (int)ArgonVoiceNative.argon_voice_audio_sample_rate();
        _channels = (int)ArgonVoiceNative.argon_voice_audio_channels();
        _frameSamples = _sampleRate / 100 * _channels;
    }

    /// <summary>
    /// Puts the device into call mode and starts playback. Idempotent.
    /// </summary>
    /// <remarks>
    /// Playback runs for the whole call, not only while someone is talking: the
    /// engine returns silence when nobody is, and a track that is torn down and
    /// rebuilt between utterances would clip the start of each one.
    /// </remarks>
    public void Start()
    {
        lock (_gate)
        {
            if (_disposed || _started)
            {
                return;
            }

            _started = true;
            AcquireFocus();
            OpenDevices();
        }
    }

    /// <summary>Must be called under <see cref="_gate"/>.</summary>
    private void OpenDevices()
    {
        _speaker = BuildSpeaker();

        if (_speaker is not null)
        {
            _speaker.Play();
            _playing = true;

            _playoutThread = new Thread(PlayoutLoop)
            {
                Name = "argon-voice-playout",
                IsBackground = true,
            };
            _playoutThread.Start();
        }

        // The mic may already have been unmuted before the call existed.
        Reconcile();
    }

    /// <summary>
    /// Closes both devices while leaving the call, the audio mode and the focus request alone.
    /// </summary>
    /// <remarks>
    /// The focus request in particular has to survive: abandoning it is how you stop being told
    /// when focus comes back, so a call interrupted by an incoming phone call would go silent and
    /// stay that way.
    /// </remarks>
    private void CloseDevices()
    {
        Thread? playout;

        lock (_gate)
        {
            StopCapturing();

            playout = _playoutThread;
            _playoutThread = null;
            _playing = false;
        }

        // Joined outside the lock: the loop takes it on the way out, so holding it here would
        // deadlock. A write of one frame is all it can still be blocked on.
        playout?.Join(TimeSpan.FromSeconds(1));

        lock (_gate)
        {
            if (_speaker is not null)
            {
                TryCatch(() => _speaker.Stop(), "stopping the speaker");
                _speaker.Release();
                _speaker.Dispose();
                _speaker = null;
            }
        }
    }

    /// <summary>
    /// Opens or closes the microphone. Idempotent in both directions.
    /// </summary>
    /// <remarks>
    /// Called on mute as well as on hang-up. Muting could be left to the SFU — the
    /// track is muted there regardless — but keeping a recorder open that nobody
    /// listens to costs battery, and on most Android builds it also keeps the
    /// microphone indicator lit, which reads as the app spying on you.
    /// </remarks>
    public void SetCapturing(bool capturing)
    {
        lock (_gate)
        {
            if (_disposed)
            {
                return;
            }

            _micWanted = capturing;
            Reconcile();
        }
    }

    /// <summary>
    /// Opens the microphone when it is both unmuted and in a call, closes it otherwise.
    /// Must be called under <see cref="_gate"/>.
    /// </summary>
    /// <remarks>
    /// The two conditions are tracked separately because they arrive separately and in either
    /// order: the app restores the last mute state at launch, long before anyone joins anything.
    /// Acting on the mute alone opens the recorder outside a call — which lights the system
    /// microphone indicator with nothing to justify it, and fills the capture queue with audio no
    /// published track exists to carry.
    /// </remarks>
    private void Reconcile()
    {
        var wanted = _started && _micWanted;

        if (wanted == _capturing)
        {
            return;
        }

        if (!wanted)
        {
            StopCapturing();
            return;
        }

        _microphone = BuildMicrophone();

        if (_microphone is null)
        {
            return;
        }

        AttachEffects(_microphone.AudioSessionId);
        _microphone.StartRecording();
        _capturing = true;

        _captureThread = new Thread(CaptureLoop)
        {
            Name = "argon-voice-capture",
            IsBackground = true,
        };
        _captureThread.Start();
    }

    /// <summary>
    /// Stops both directions and hands the device back. Idempotent.
    /// </summary>
    public void Stop()
    {
        lock (_gate)
        {
            // _micWanted is left alone: it is the user's mute setting, and it has to survive a
            // call ending so the next one starts the way they left it.
            _started = false;
            _interrupted = false;
        }

        CloseDevices();

        lock (_gate)
        {
            ReleaseFocus();
        }
    }

    public void Dispose()
    {
        lock (_gate)
        {
            if (_disposed)
            {
                return;
            }

            _disposed = true;
        }

        Stop();
    }

    // -- capture -----------------------------------------------------------

    private void CaptureLoop()
    {
        // The default is a background priority that Android will happily starve.
        Android.OS.Process.SetThreadPriority(Android.OS.ThreadPriority.UrgentAudio);

        var buffer = new short[_frameSamples];
        var handle = _handle;
        var sampleRate = (uint)_sampleRate;
        var channels = (uint)_channels;

        while (_capturing)
        {
            var microphone = _microphone;

            if (microphone is null)
            {
                break;
            }

            // Blocks until a full frame exists. A negative result is an error code
            // (ERROR_INVALID_OPERATION and friends), not a short read.
            var read = microphone.Read(buffer, 0, buffer.Length);

            if (read <= 0)
            {
                if (read < 0 && _capturing)
                {
                    Log($"AudioRecord.Read returned {read}; stopping capture");
                    break;
                }

                continue;
            }

            unsafe
            {
                fixed (short* samples = buffer)
                {
                    // Never blocks, and drops rather than queues when the encoder
                    // is behind — so this loop always comes straight back to Read
                    // and the recorder never overruns.
                    ArgonVoiceNative.argon_voice_push_capture(
                        (ArgonVoiceHandle*)handle,
                        samples,
                        (uint)(read / _channels),
                        sampleRate,
                        channels);
                }
            }

            ReportLevel(buffer, read);
        }
    }

    /// <summary>
    /// Measures the frame and hands the level out, smoothed.
    /// </summary>
    /// <remarks>
    /// <para>The same curve as the web client's VU meter — peak, one pole, fixed gain. Matching it
    /// is the point: the same voice has to move the same amount on both clients, or the meter
    /// becomes a per-platform opinion. See <c>packages/audio/worklets/vu-meter-light.js</c>, which
    /// does <c>env = env * 0.8 + peak * 0.2</c> per 128-sample block and scales by 150.</para>
    ///
    /// <para>The coefficient differs because the block does: the worklet smooths every 2.7 ms for a
    /// time constant near 12 ms, and these frames are 10 ms, so the equivalent pole is
    /// <c>1 - e^(-10/12)</c>. Copying 0.2 across would have smoothed four times too slowly.</para>
    ///
    /// <para>An RMS-in-decibels curve was tried first and was wrong for this: with a -60 dBFS floor
    /// a quiet room already reads a third of full scale, so the meter sits high and barely moves
    /// when someone speaks — indistinguishable, on screen, from a meter that is not working.</para>
    ///
    /// <para>Reported every fifth frame, so 20 Hz rather than 100. Faster than the eye needs, and it
    /// keeps this off the dispatcher a hundred times a second.</para>
    /// </remarks>
    private void ReportLevel(short[] frame, int count)
    {
        if (_onLevel is null || count <= 0)
        {
            return;
        }

        var peak = 0;

        for (var i = 0; i < count; i++)
        {
            var sample = Math.Abs((int)frame[i]);

            if (sample > peak)
            {
                peak = sample;
            }
        }

        var normalised = peak / (float)short.MaxValue;

        // The gain applies to the reported value, not to the envelope. Folding it into the state
        // would feed a gained, clamped number back into the next step, and the meter would climb to
        // full scale on any sustained sound and stay there.
        _envelope += (normalised - _envelope) * LevelPole;

        var level = Math.Min(1f, _envelope * LevelGain);

        if (++_levelFrames < 5)
        {
            return;
        }

        _levelFrames = 0;

        // A rate cap alone still posts twenty identical values a second through the dispatcher
        // while nobody is talking, which is the common case for most of a call. Only a level that
        // actually moved is worth waking the UI for; 0.02 is well under what the eye resolves on
        // the orb, and silence now costs nothing at all.
        if (Math.Abs(level - _reported) < 0.02f && level > 0.001f == _reported > 0.001f)
        {
            return;
        }

        _reported = level;

        try
        {
            _onLevel(level);
        }
        catch (Exception e)
        {
            Log($"level callback threw: {e.Message}");
        }
    }

    /// <summary>Drops the meter to zero and forgets the envelope, so the next call starts clean.</summary>
    private void ReportSilence()
    {
        _envelope = 0f;
        _levelFrames = 0;

        if (_onLevel is null || _reported == 0f)
        {
            return;
        }

        _reported = 0f;

        try
        {
            _onLevel(0f);
        }
        catch (Exception e)
        {
            Log($"level callback threw: {e.Message}");
        }
    }

    /// <summary>Must be called under <see cref="_gate"/>.</summary>
    private void StopCapturing()
    {
        if (!_capturing)
        {
            return;
        }

        _capturing = false;

        var thread = _captureThread;
        _captureThread = null;

        if (_microphone is not null)
        {
            // Stop first: it unblocks the Read the loop is sitting in.
            TryCatch(() => _microphone.Stop(), "stopping the microphone");
        }

        thread?.Join(TimeSpan.FromSeconds(1));

        // Silence has to be reported, not merely stopped being reported. The meter is only ever
        // told about frames, so muting mid-word leaves the orb frozen at whatever the last one
        // read — lit up around a microphone that is no longer open.
        ReportSilence();

        DetachEffects();

        if (_microphone is not null)
        {
            _microphone.Release();
            _microphone.Dispose();
            _microphone = null;
        }
    }

    // -- playout -----------------------------------------------------------

    private void PlayoutLoop()
    {
        Android.OS.Process.SetThreadPriority(Android.OS.ThreadPriority.UrgentAudio);

        var buffer = new short[_frameSamples];
        var handle = _handle;
        var sampleRate = (uint)_sampleRate;
        var channels = (uint)_channels;
        var perChannel = (uint)(_frameSamples / _channels);

        while (_playing)
        {
            unsafe
            {
                fixed (short* samples = buffer)
                {
                    // Always fills the whole buffer, with silence when there is
                    // nothing to play, so the write below is unconditional and the
                    // speaker keeps its cadence between utterances.
                    ArgonVoiceNative.argon_voice_pull_playout(
                        (ArgonVoiceHandle*)handle,
                        samples,
                        perChannel,
                        sampleRate,
                        channels);
                }
            }

            var speaker = _speaker;

            if (speaker is null)
            {
                break;
            }

            // Blocks until the device has room. This is the clock for everything
            // downstream of it, including how often the mixer runs.
            var written = speaker.Write(buffer, 0, buffer.Length);

            if (written < 0 && _playing)
            {
                Log($"AudioTrack.Write returned {written}; stopping playout");
                break;
            }
        }
    }

    // -- device construction -----------------------------------------------

    private AudioRecord? BuildMicrophone()
    {
        var minimum = AudioRecord.GetMinBufferSize(
            _sampleRate,
            ChannelIn.Mono,
            Android.Media.Encoding.Pcm16bit);

        if (minimum <= 0)
        {
            Log($"AudioRecord.GetMinBufferSize refused 48 kHz mono ({minimum})");
            return null;
        }

        // Four frames of headroom above whatever the device asks for. The loop reads
        // one frame at a time; the surplus is what absorbs a scheduling hiccup
        // without the recorder dropping samples on the floor.
        var bytes = Math.Max(minimum, _frameSamples * sizeof(short) * 4);

        try
        {
            // The plain constructor rather than AudioRecord.Builder: the builder
            // configures the format through AudioFormat.Builder, whose SetChannelMask
            // is bound as taking a ChannelOut, and the input and output mono
            // constants are different values. This overload takes the input one.
            var record = new AudioRecord(
                // Asks the device for its own voice processing — echo cancellation
                // above all, which we have no software fallback for.
                AudioSource.VoiceCommunication,
                _sampleRate,
                ChannelIn.Mono,
                Android.Media.Encoding.Pcm16bit,
                bytes);

            if (record.State != State.Initialized)
            {
                Log($"AudioRecord came up in state {record.State}");
                record.Release();
                record.Dispose();
                return null;
            }

            return record;
        }
        catch (Exception e)
        {
            // The usual cause is RECORD_AUDIO not actually being granted, which
            // throws rather than returning an uninitialised recorder.
            Log($"could not open the microphone: {e.Message}");
            return null;
        }
    }

    private AudioTrack? BuildSpeaker()
    {
        var minimum = AudioTrack.GetMinBufferSize(
            _sampleRate,
            ChannelOut.Mono,
            Android.Media.Encoding.Pcm16bit);

        if (minimum <= 0)
        {
            Log($"AudioTrack.GetMinBufferSize refused 48 kHz mono ({minimum})");
            return null;
        }

        var bytes = Math.Max(minimum, _frameSamples * sizeof(short) * 4);

        try
        {
            var attributes = new AudioAttributes.Builder()
                // VoiceCommunication is what routes this to the earpiece rather than
                // the media speaker, puts it under the in-call volume stream, and
                // lets the platform pair it with the recorder for echo cancellation.
                .SetUsage(AudioUsageKind.VoiceCommunication)!
                .SetContentType(AudioContentType.Speech)!
                .Build();

            var format = new AudioFormat.Builder()
                .SetEncoding(Android.Media.Encoding.Pcm16bit)!
                .SetSampleRate(_sampleRate)!
                .SetChannelMask(ChannelOut.Mono)!
                .Build();

            var track = new AudioTrack.Builder()
                .SetAudioAttributes(attributes!)!
                .SetAudioFormat(format!)!
                .SetBufferSizeInBytes(bytes)!
                .SetTransferMode(AudioTrackMode.Stream)!
                .Build();

            if (track.State != AudioTrackState.Initialized)
            {
                Log($"AudioTrack came up in state {track.State}");
                track.Release();
                track.Dispose();
                return null;
            }

            return track;
        }
        catch (Exception e)
        {
            Log($"could not open the speaker: {e.Message}");
            return null;
        }
    }

    private void AttachEffects(int sessionId)
    {
        // All three are optional on any given device, and each reports separately.
        // Where one is missing there is no software substitute in this pipeline, so
        // the absence is worth a log line rather than a silent shrug.
        if (AcousticEchoCanceler.IsAvailable)
        {
            _aec = AcousticEchoCanceler.Create(sessionId);
            _aec?.SetEnabled(true);
        }
        else
        {
            Log("no hardware echo canceller on this device; expect echo on speaker");
        }

        if (NoiseSuppressor.IsAvailable)
        {
            _ns = NoiseSuppressor.Create(sessionId);
            _ns?.SetEnabled(true);
        }

        if (AutomaticGainControl.IsAvailable)
        {
            _agc = AutomaticGainControl.Create(sessionId);
            _agc?.SetEnabled(true);
        }
    }

    private void DetachEffects()
    {
        _aec?.Release();
        _aec?.Dispose();
        _aec = null;

        _ns?.Release();
        _ns?.Dispose();
        _ns = null;

        _agc?.Release();
        _agc?.Dispose();
        _agc = null;
    }

    // -- focus and mode ----------------------------------------------------

    private void AcquireFocus()
    {
        _manager = Android.App.Application.Context.GetSystemService(
            Android.Content.Context.AudioService) as AudioManager;

        if (_manager is null)
        {
            Log("no AudioManager; leaving the audio mode alone");
            return;
        }

        _previousMode = _manager.Mode;

        // Switches the device to its telephony path: earpiece routing, the in-call
        // volume stream, and on most builds the platform's own echo cancellation.
        _manager.Mode = Mode.InCommunication;

        var attributes = new AudioAttributes.Builder()
            .SetUsage(AudioUsageKind.VoiceCommunication)!
            .SetContentType(AudioContentType.Speech)!
            .Build();

        // Exclusive rather than transient: a call should silence music outright, not
        // duck it, and should not be interrupted by a notification chime.
        _listener = new FocusListener(this);
        _focus = new AudioFocusRequestClass.Builder(AudioFocus.GainTransientExclusive)
            .SetAudioAttributes(attributes!)!
            .SetOnAudioFocusChangeListener(_listener)!
            .Build();

        var granted = _manager.RequestAudioFocus(_focus!);

        if (granted != AudioFocusRequest.Granted)
        {
            // Not fatal — the call still works, it just shares the device with
            // whatever else is playing.
            Log($"audio focus request returned {granted}");
        }

        _routing = new RoutingWatcher(this);
        _manager.RegisterAudioDeviceCallback(_routing, null);
        Route();
    }

    private void ReleaseFocus()
    {
        if (_manager is null)
        {
            return;
        }

        if (_routing is not null)
        {
            var routing = _routing;
            _routing = null;
            TryCatch(() => _manager.UnregisterAudioDeviceCallback(routing), "unregistering routing");
            routing.Dispose();
        }

        if (_focus is not null)
        {
            TryCatch(() => _manager.AbandonAudioFocusRequest(_focus), "abandoning audio focus");
            _focus.Dispose();
            _focus = null;
        }

        _listener?.Dispose();
        _listener = null;

        if (OperatingSystem.IsAndroidVersionAtLeast(31))
        {
            try
            {
                _manager.ClearCommunicationDevice();
            }
            catch (Exception e)
            {
                Log($"clearing the communication device failed: {e.Message}");
            }
        }

        TryCatch(() => _manager.Mode = _previousMode, "restoring the audio mode");
        _manager = null;
    }

    /// <summary>
    /// Sends the call to the best device currently attached.
    /// </summary>
    /// <remarks>
    /// Android does route <see cref="AudioUsageKind.VoiceCommunication"/> sensibly on its own, but
    /// it decides once. Plugging in a headset mid-call is common and the platform does not always
    /// move an already-open stream, so this re-states the choice whenever the device list changes.
    ///
    /// The order is the one users expect from a phone: anything they deliberately attached wins,
    /// and the earpiece is the fallback — never the loudspeaker, which should stay an explicit
    /// choice rather than something a reconnecting headset can cause.
    /// </remarks>
    private void Route()
    {
        if (_manager is null || !OperatingSystem.IsAndroidVersionAtLeast(31))
        {
            // Below API 31 there is no way to choose without the deprecated speakerphone
            // toggle, and the platform's own routing for this usage is reasonable.
            return;
        }

        var preferred = new[]
        {
            AudioDeviceType.BluetoothSco,
            AudioDeviceType.WiredHeadset,
            AudioDeviceType.WiredHeadphones,
            AudioDeviceType.UsbHeadset,
            AudioDeviceType.BuiltinEarpiece,
        };

        var available = _manager.AvailableCommunicationDevices;

        if (available is null)
        {
            return;
        }

        foreach (var kind in preferred)
        {
            foreach (var device in available)
            {
                if (device.Type != kind)
                {
                    continue;
                }

                if (_manager.CommunicationDevice?.Id == device.Id)
                {
                    return;
                }

                try
                {
                    _manager.SetCommunicationDevice(device);
                    Log($"routed to {kind}");
                }
                catch (Exception e)
                {
                    Log($"could not route to {kind}: {e.Message}");
                }

                return;
            }
        }
    }

    /// <summary>
    /// Pauses the call's devices while something more important owns the audio.
    /// </summary>
    /// <remarks>
    /// Losing focus is usually an incoming phone call. Holding the microphone through one is both
    /// pointless and, on some builds, impossible — so the devices are released and reopened on the
    /// way back. The room stays connected throughout: this is a device concern, not a session one,
    /// and dropping the call because a bank rang would be worse than a few seconds of silence.
    /// </remarks>
    private void OnFocusChanged(AudioFocus change)
    {
        Log($"audio focus {change}");

        switch (change)
        {
            case AudioFocus.Loss:
            case AudioFocus.LossTransient:
            case AudioFocus.LossTransientCanDuck:
                bool interrupt;

                lock (_gate)
                {
                    // Remembered separately from the user's mute, so the call comes back the way
                    // they left it rather than unmuted. `_started` stays true: the call is still
                    // running, it just has no devices for the moment.
                    interrupt = _started && !_interrupted;
                    _interrupted = _started;
                }

                if (interrupt)
                {
                    CloseDevices();
                }

                break;

            case AudioFocus.Gain:
                bool resume;

                lock (_gate)
                {
                    resume = _interrupted && _started && !_disposed;
                    _interrupted = false;
                }

                if (resume)
                {
                    lock (_gate)
                    {
                        OpenDevices();
                    }

                    Route();
                }

                break;
        }
    }

    /// <summary>Bridges Android's focus callback back to <see cref="OnFocusChanged"/>.</summary>
    private sealed class FocusListener(AndroidAudioDevice owner)
        : Java.Lang.Object, AudioManager.IOnAudioFocusChangeListener
    {
        public void OnAudioFocusChange(AudioFocus focusChange) => owner.OnFocusChanged(focusChange);
    }

    /// <summary>Bridges device arrivals and departures back to <see cref="Route"/>.</summary>
    private sealed class RoutingWatcher(AndroidAudioDevice owner) : AudioDeviceCallback
    {
        public override void OnAudioDevicesAdded(AudioDeviceInfo[]? addedDevices) => owner.Route();

        public override void OnAudioDevicesRemoved(AudioDeviceInfo[]? removedDevices) => owner.Route();
    }

    // -- plumbing ----------------------------------------------------------

    private static void TryCatch(Action action, string what)
    {
        try
        {
            action();
        }
        catch (Exception e)
        {
            Log($"{what} failed: {e.Message}");
        }
    }

    private static void Log(string message) =>
        Android.Util.Log.Warn("argon-voice", $"audio: {message}");
}
#endif
