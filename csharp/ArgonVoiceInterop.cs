namespace Argon.Mobile.Voice.Interop;

/// <summary>
/// The constants of the native ABI. csbindgen only generates functions and structs,
/// so these are mirrored by hand from <c>native/argon-voice/src/ffi.rs</c>.
/// Keep the two in sync; <see cref="ArgonVoiceAbi.Version"/> is asserted at startup
/// so a stale <c>libargon_voice.so</c> in the APK fails loudly rather than quietly.
/// </summary>
internal static class ArgonVoiceAbi
{
    /// <summary>
    /// Must equal <c>argon_voice_abi_version()</c>.
    /// <list type="bullet">
    /// <item>1 — status + levels only.</item>
    /// <item>2 — added the room-event callback, the room model structs and the
    /// snapshot API.</item>
    /// <item>3 — audio I/O belongs to the caller: <c>argon_voice_push_capture</c>
    /// and <c>argon_voice_pull_playout</c>. The v2 signatures are unchanged, but a
    /// host that does not drive those two now connects to a silent room.</item>
    /// </list>
    /// </summary>
    public const uint Version = 3;

    // Result codes. OK only means "accepted"; connection outcomes arrive on the
    // status callback.
    public const int Ok = 0;
    public const int ErrHandle = -1;
    public const int ErrArg = -2;
    public const int ErrPanic = -3;
    public const int ErrRuntime = -4;
    public const int ErrClosed = -5;
    public const int ErrPlatform = -6;

    // Connection states. Mirror Argon.Mobile.Services.VoiceConnection.
    public const int StateDisconnected = 0;
    public const int StateConnecting = 1;
    public const int StateConnected = 2;
    public const int StateReconnecting = 3;
    public const int StateFailed = 4;

    /// <summary>Reported as the RTT until an ICE candidate pair produces one.</summary>
    public const int RttUnknown = -1;

    // Connection quality, worst to best. Mirror VoiceQuality.
    public const int QualityLost = 0;
    public const int QualityPoor = 1;
    public const int QualityGood = 2;
    public const int QualityExcellent = 3;

    // Track kinds. Mirror VoiceTrackKind.
    public const int TrackKindUnknown = 0;
    public const int TrackKindAudio = 1;
    public const int TrackKindVideo = 2;

    // Track sources. Mirror VoiceTrackSource.
    public const int SourceUnknown = 0;
    public const int SourceCamera = 1;
    public const int SourceMicrophone = 2;
    public const int SourceScreenshare = 3;
    public const int SourceScreenshareAudio = 4;

    // Room event kinds. Mirror VoiceRoomEventKind.
    public const int EventRoomReset = 0;
    public const int EventParticipantJoined = 1;
    public const int EventParticipantLeft = 2;
    public const int EventParticipantUpdated = 3;
    public const int EventParticipantState = 4;
    public const int EventTrackPublished = 5;
    public const int EventTrackUnpublished = 6;
    public const int EventTrackSubscribed = 7;
    public const int EventTrackUnsubscribed = 8;
    public const int EventTrackMuted = 9;
    public const int EventTrackUnmuted = 10;

    public static string Describe(int code) => code switch
    {
        Ok => "ok",
        ErrHandle => "invalid engine handle",
        ErrArg => "invalid argument",
        ErrPanic => "a panic was caught inside the native engine",
        ErrRuntime => "the native engine could not start its runtime",
        ErrClosed => "the native engine has shut down",
        ErrPlatform => "libwebrtc could not bind to the Android JavaVM/Context",
        _ => $"unknown native error {code}",
    };
}

/// <summary>
/// Thrown when a native call returns a non-<see cref="ArgonVoiceAbi.Ok"/> code.
/// </summary>
public class ArgonVoiceException : Exception
{
    internal ArgonVoiceException(int code, string operation)
        : base($"{operation} failed: {ArgonVoiceAbi.Describe(code)}")
    {
        Code = code;
    }

    private protected ArgonVoiceException(int code, string message, bool _)
        : base(message)
    {
        Code = code;
    }

    public int Code { get; }
}

/// <summary>
/// The dial did not succeed — refused, unreachable, rejected token, or out of retries.
///
/// This is separate from <see cref="ArgonVoiceException"/> because the ABI has no result code for
/// it: connection outcomes arrive on the status callback, not as a return value, so there is
/// nothing to describe. Reusing <c>ErrClosed</c> here would say "the native engine has shut down",
/// which is false — the engine is alive and can be dialled again.
/// </summary>
public sealed class VoiceConnectFailedException : ArgonVoiceException
{
    internal VoiceConnectFailedException()
        : base(ArgonVoiceAbi.Ok, "the call could not be connected", true)
    {
    }
}
