using R3;

namespace Argon.Mobile.Services;

/// <summary>Connection quality as the SFU scores it. Ordered worst to best.</summary>
public enum VoiceQuality
{
    Lost = 0,
    Poor = 1,
    Good = 2,
    Excellent = 3,
}

public enum VoiceTrackKind
{
    Unknown = 0,
    Audio = 1,
    Video = 2,
}

/// <summary>
/// Where a track comes from. LiveKit models screen sharing as a <i>source</i>, not a
/// kind: a shared screen is a <see cref="VoiceTrackKind.Video"/> track with source
/// <see cref="Screenshare"/>, and its audio is a separate
/// <see cref="VoiceTrackKind.Audio"/> track with source <see cref="ScreenshareAudio"/>.
/// So (Kind, Source) together are the full classification.
/// </summary>
public enum VoiceTrackSource
{
    Unknown = 0,
    Camera = 1,
    Microphone = 2,
    Screenshare = 3,
    ScreenshareAudio = 4,
}

public enum VoiceRoomEventKind
{
    /// <summary>The roster was emptied. Drop everything; the new session's
    /// <see cref="ParticipantJoined"/> events follow immediately.</summary>
    RoomReset = 0,
    ParticipantJoined = 1,
    ParticipantLeft = 2,
    /// <summary>Name, metadata, attributes or permissions changed.</summary>
    ParticipantUpdated = 3,
    /// <summary>Speaking, aggregate mute or connection quality changed.</summary>
    ParticipantState = 4,
    TrackPublished = 5,
    TrackUnpublished = 6,
    TrackSubscribed = 7,
    TrackUnsubscribed = 8,
    TrackMuted = 9,
    TrackUnmuted = 10,
}

/// <summary>
/// A participant as LiveKit sees them.
/// </summary>
/// <param name="Identity">
/// The LiveKit identity, verbatim and unparsed. The Argon server issues the join
/// token, so for real users this is the user id in canonical <see cref="Guid"/>
/// form — but agents, SIP callers and egress workers legitimately have identities
/// that are not Guids, so it is exposed as a string. Use <see cref="UserId"/> when
/// you want the Argon user.
/// </param>
/// <param name="IsMuted">
/// True when nothing this participant publishes can currently be heard: every audio
/// publication is muted, or there is none. Aggregated from the track list, because
/// LiveKit has no participant-level mute.
/// </param>
public sealed record VoiceParticipant(
    string Identity,
    string Sid,
    string Name,
    string Metadata,
    bool IsLocal,
    bool IsSpeaking,
    bool IsMuted,
    VoiceQuality Quality,
    float AudioLevel)
{
    /// <summary>
    /// <see cref="Identity"/> parsed as an Argon user id, or null when the
    /// participant is not one of ours.
    /// </summary>
    public Guid? UserId => Guid.TryParse(Identity, out var id) ? id : null;
}

/// <param name="Subscribed">
/// Remote tracks: whether we are currently receiving it. Always true for local
/// tracks, where the question does not apply.
/// </param>
public sealed record VoiceTrack(
    string Sid,
    string Name,
    string OwnerIdentity,
    VoiceTrackKind Kind,
    VoiceTrackSource Source,
    bool Muted,
    bool Subscribed,
    bool IsLocal);

/// <param name="Track">Null for participant-only events.</param>
public sealed record VoiceRoomEvent(
    VoiceRoomEventKind Kind,
    VoiceParticipant Participant,
    VoiceTrack? Track);

/// <summary>A consistent view of the room at one instant.</summary>
public sealed record VoiceRoom(
    IReadOnlyList<VoiceParticipant> Participants,
    IReadOnlyList<VoiceTrack> Tracks,
    VoiceConnection State,
    int Rtt)
{
    public static readonly VoiceRoom Empty = new(
        Array.Empty<VoiceParticipant>(),
        Array.Empty<VoiceTrack>(),
        VoiceConnection.Disconnected,
        -1);

    public IEnumerable<VoiceTrack> TracksOf(VoiceParticipant participant) =>
        Tracks.Where(track => track.OwnerIdentity == participant.Identity);
}

/// <summary>
/// LiveKit's own view of the room, additive to <see cref="IVoiceEngine"/>.
///
/// <para>The original design deliberately withheld this: the Argon server's event
/// stream is authoritative on membership, and two sources of truth for the same
/// facts is a bug factory. That was overruled — server events are not always
/// convenient to trust, and existing client code is coupled to LiveKit's model
/// directly. So both views are available, and the consumer chooses. When they
/// disagree about who is in the room, the server is still right; this is what the
/// media plane happens to believe.</para>
///
/// <para>Kept as a separate interface rather than folded into
/// <see cref="IVoiceEngine"/> so that <c>MockVoiceEngine</c> and anything else that
/// only needs the media plane is unaffected. Consumers that want the roster take a
/// dependency on this; consumers that only carry audio do not. Fold it into
/// <see cref="IVoiceEngine"/> if you would rather have one interface — nothing here
/// depends on the split.</para>
///
/// <para><b>Threading.</b> Same as <see cref="IVoiceEngine"/>: everything is
/// published from a thread-pool pump, never the UI thread and never a native
/// thread. Observe onto the dispatcher before binding.</para>
/// </summary>
public interface IVoiceEngineExtended : IVoiceEngine
{
    /// <summary>
    /// The current roster, replayed to late subscribers. Rebuilt from
    /// <see cref="RoomEvents"/> by the engine, so it is always consistent with the
    /// deltas already delivered.
    /// </summary>
    Observable<VoiceRoom> Room { get; }

    /// <summary>
    /// The raw delta stream. Hot: subscribers only see events from the moment they
    /// subscribe, which is why <see cref="Room"/> exists. Use this when you care
    /// about the transition rather than the state — "X started sharing their
    /// screen" rather than "X is sharing their screen".
    /// </summary>
    Observable<VoiceRoomEvent> RoomEvents { get; }

    /// <summary>
    /// Reads the engine's current room model directly, bypassing the event pump.
    ///
    /// <para><see cref="Room"/> covers almost every case. Reach for this only when
    /// you need a value that cannot be stale by even one queued event — the result
    /// may be <i>newer</i> than the last delta delivered to subscribers, never
    /// older.</para>
    /// </summary>
    VoiceRoom Snapshot();
}
