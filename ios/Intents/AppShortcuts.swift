// What Siri and the Shortcuts app offer besides the actions of the widgets' buttons
// (PlayerIntents.swift, which says how these files get into the app), and the phrases
// that work without anything being set up. The Korean phrases are in
// ios/ko.lproj/AppShortcuts.strings, everything else that is read or spoken in
// Localizable.strings beside it.
import AppIntents
import Foundation

struct PlayIntent: AppIntent {
    static var title: LocalizedStringResource { "Play" }
    static var description: IntentDescription? {
        IntentDescription("Plays the music in OnEum from where it was paused.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("play")
        return .result()
    }
}

struct PauseIntent: AppIntent {
    static var title: LocalizedStringResource { "Pause" }
    static var description: IntentDescription? {
        IntentDescription("Pauses the music in OnEum.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("pause")
        return .result()
    }
}

struct ShuffleFavoritesIntent: AppIntent {
    static var title: LocalizedStringResource { "Shuffle Favorites" }
    static var description: IntentDescription? {
        IntentDescription("Plays your favorite songs in OnEum in a shuffled order.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("shuffle_favorites")
        return .result()
    }
}

/// A playlist of the app's library. Its number is never given to another playlist, and
/// stays when it is renamed.
struct PlaylistEntity: AppEntity, Decodable {
    static var typeDisplayRepresentation: TypeDisplayRepresentation { "Playlist" }
    static var defaultQuery: PlaylistQuery { PlaylistQuery() }

    let id: Int
    let name: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(title: "\(name)")
    }
}

struct PlaylistQuery: EntityStringQuery {
    func suggestedEntities() async throws -> [PlaylistEntity] {
        let told = try await oneumDo("playlists")
        guard let lists = try? JSONDecoder().decode([PlaylistEntity].self, from: Data(told.utf8))
        else { throw OneumProblem.notReady }
        return lists
    }

    func entities(for identifiers: [Int]) async throws -> [PlaylistEntity] {
        try await suggestedEntities().filter { identifiers.contains($0.id) }
    }

    func entities(matching string: String) async throws -> [PlaylistEntity] {
        try await suggestedEntities().filter { $0.name.localizedStandardContains(string) }
    }
}

let whichPlaylist = inAppLanguage("Which playlist?")

struct PlayPlaylistIntent: AppIntent {
    static var title: LocalizedStringResource { "Play Playlist" }
    static var description: IntentDescription? {
        IntentDescription("Plays a playlist of OnEum from its first song.")
    }
    static var parameterSummary: some ParameterSummary { Summary("Play \(\.$playlist)") }

    @Parameter(title: "Playlist", requestValueDialog: IntentDialog(whichPlaylist))
    var playlist: PlaylistEntity

    func perform() async throws -> some IntentResult {
        try await oneumDo("play_playlist \(playlist.id)")
        return .result()
    }
}

// (See PlayerIntents.swift. A pause starts no sound, but it is for the same player.)
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension PlayIntent: AudioStartingIntent {}
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension ShuffleFavoritesIntent: AudioStartingIntent {}
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension PlayPlaylistIntent: AudioStartingIntent {}
@available(iOS 17.0, *)
extension PlayIntent: AudioPlaybackIntent {}
@available(iOS 17.0, *)
extension PauseIntent: AudioPlaybackIntent {}
@available(iOS 17.0, *)
extension ShuffleFavoritesIntent: AudioPlaybackIntent {}
@available(iOS 17.0, *)
extension PlayPlaylistIntent: AudioPlaybackIntent {}

struct OneumShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: PlayPauseIntent(),
            phrases: [
                "Play or pause \(.applicationName)",
                "Play or pause the music in \(.applicationName)",
            ],
            shortTitle: "Play/Pause", systemImageName: "playpause.fill")
        AppShortcut(
            intent: PlayIntent(),
            phrases: [
                "Play \(.applicationName)",
                "Play music in \(.applicationName)",
                "Resume \(.applicationName)",
            ],
            shortTitle: "Play", systemImageName: "play.fill")
        AppShortcut(
            intent: PauseIntent(),
            phrases: [
                "Pause \(.applicationName)",
                "Pause the music in \(.applicationName)",
            ],
            shortTitle: "Pause", systemImageName: "pause.fill")
        AppShortcut(
            intent: NextSongIntent(),
            phrases: [
                "Next song in \(.applicationName)",
                "Skip this song in \(.applicationName)",
            ],
            shortTitle: "Next Song", systemImageName: "forward.fill")
        AppShortcut(
            intent: PreviousSongIntent(),
            phrases: [
                "Previous song in \(.applicationName)",
                "Go back a song in \(.applicationName)",
            ],
            shortTitle: "Previous Song", systemImageName: "backward.fill")
        AppShortcut(
            intent: ShuffleFavoritesIntent(),
            phrases: [
                "Shuffle my favorites in \(.applicationName)",
                "Play my favorites in \(.applicationName)",
            ],
            shortTitle: "Shuffle Favorites", systemImageName: "shuffle")
        AppShortcut(
            intent: PlayPlaylistIntent(),
            phrases: [
                "Play \(\.$playlist) in \(.applicationName)",
                "Play the playlist \(\.$playlist) in \(.applicationName)",
                "Play a playlist in \(.applicationName)",
            ],
            shortTitle: "Play Playlist", systemImageName: "music.note.list")
    }
}

/// The app has other playlists than it had, or calls them something else: the names
/// that Siri listens for are read again. Called by the Rust side.
@_cdecl("oneum_intents_playlists_changed")
public func oneumIntentsPlaylistsChanged() {
    OneumShortcuts.updateAppShortcutParameters()
}
