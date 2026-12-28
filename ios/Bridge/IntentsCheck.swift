// For the smoke test (scripts/dev/smoke-ios.sh): carries the app's intents out as the
// system does once it has started the app, by making one and calling its `perform()`.
// Only in builds that listen to verification scripts (build.rs leaves it out of the
// others).
import AppIntents
import Foundation

/// The intent `words` name, and what came of it: "done", or the words the listener is
/// told instead.
@_cdecl("oneum_intents_perform")
public func oneumIntentsPerform(
    _ words: UnsafePointer<CChar>, _ context: UnsafeMutableRawPointer?,
    _ answer: @escaping OneumAnswer
) {
    let words = String(cString: words)
    nonisolated(unsafe) let context = context
    Task.detached {
        let said: String
        do {
            said = try await carryOut(words)
        } catch let problem as CustomLocalizedStringResourceConvertible {
            said = String(localized: problem.localizedStringResource)
        } catch {
            said = "failed: \(error)"
        }
        said.withCString { answer(context, 0, $0) }
    }
}

private func carryOut(_ words: String) async throws -> String {
    let parts = words.split(separator: " ", maxSplits: 1).map(String.init)
    let rest = parts.count > 1 ? parts[1] : ""
    switch parts.first {
    case "play": _ = try await PlayIntent().perform()
    case "pause": _ = try await PauseIntent().perform()
    case "toggle": _ = try await PlayPauseIntent().perform()
    case "next": _ = try await NextSongIntent().perform()
    case "previous": _ = try await PreviousSongIntent().perform()
    case "shuffle_favorites": _ = try await ShuffleFavoritesIntent().perform()
    case "playlists":
        return try await PlaylistQuery().suggestedEntities().map(\.name).joined(separator: ", ")
    case "play_playlist":
        // As with a name that was spoken: looked for, and then found again by its number.
        let query = PlaylistQuery()
        guard let named = try await query.entities(matching: rest).first,
            let playlist = try await query.entities(for: [named.id]).first
        else { return "no such playlist" }
        try await play(playlist)
    case "play_gone_playlist":
        // One that a shortcut was made for and that was deleted since.
        try await play(PlaylistEntity(id: 999_999, name: "Gone"))
    case "types":
        // The names the description of the actions gives them (Metadata.appintents):
        // the system finds them in the program by these.
        let missing = rest.split(separator: " ").map(String.init).filter { _typeByName($0) == nil }
        return missing.isEmpty ? "all there" : "missing: \(missing.joined(separator: " "))"
    case "texts":
        // Those handed to the system that it would have to look up in the app's tables.
        let texts = (1...11).compactMap { OneumProblem(rawValue: $0)?.localizedStringResource }
        let left = (texts + [whichPlaylist]).filter { $0.key != String(localized: $0) }
        return left.isEmpty ? "all as they are read" : left.map(\.key).joined(separator: " ")
    default: return "unknown"
    }
    return "done"
}

private func play(_ playlist: PlaylistEntity) async throws {
    let intent = PlayPlaylistIntent()
    intent.playlist = playlist
    _ = try await intent.perform()
}
