// The actions of the widgets' buttons, which Siri and the Shortcuts app offer too, and
// how an action reaches the app.
//
// This file is compiled three times. The app and the widget extension have it in the
// Xcode project: from there comes the description of the actions (Metadata.appintents)
// in both bundles, and the extension names the actions of its buttons by these types.
// The app's program itself is written in Rust, and build.rs links this file into it
// under the module name the description says (OnEum): the system looks the types up in
// the running program by it.
//
// An action is carried out in the app and nowhere else: the system starts the app for
// it, without showing it, where it is not running. What was asked for is handed to the
// Rust side in words (src/platform/ios/intents.rs), which answers once it is known
// what came of it.
import AppIntents
import Foundation

/// What was asked with, 0 or the number of a problem, and what was asked for in words.
public typealias OneumAnswer = @convention(c) (
    UnsafeMutableRawPointer?, Int32, UnsafePointer<CChar>?
) -> Void
public typealias OneumAsk = @convention(c) (
    UnsafePointer<CChar>?, UnsafeMutableRawPointer?, OneumAnswer?
) -> Void

enum OneumProgram {
    /// Set once, before the app's run loop starts. `nil` in the widget extension.
    nonisolated(unsafe) static var ask: OneumAsk?
}

/// Called by the Rust side as the program starts.
@_cdecl("oneum_intents_install")
public func oneumIntentsInstall(_ ask: @escaping OneumAsk) {
    OneumProgram.ask = ask
}

/// `words` as they are handed to the system while the app runs: already in the language
/// the app is in. Handed over as they are written here they would be looked up in the
/// app's tables by the program that shows them, and the Shortcuts app does not find them
/// there: it showed a Korean listener the English ones (iOS 27.0).
func inAppLanguage(_ words: LocalizedStringResource) -> LocalizedStringResource {
    LocalizedStringResource(stringLiteral: String(localized: words))
}

/// Why something was not done, in the words the listener is told. The numbers are those
/// of `Refusal` in src/app/intents.rs.
enum OneumProblem: Int32, Error, CustomLocalizedStringResourceConvertible {
    case notReady = 1
    case nothingToPlay = 2
    case lastSong = 3
    case noFavorites = 4
    case playlistGone = 5
    case playlistEmpty = 6
    case filesMissing = 7
    case cannotPlay = 8
    case soundTaken = 9
    case noOutput = 10
    case stillLoading = 11

    var localizedStringResource: LocalizedStringResource { inAppLanguage(words) }

    private var words: LocalizedStringResource {
        switch self {
        case .notReady: return "OnEum is not ready. Open the app and try again."
        case .nothingToPlay: return "There is nothing to play. Choose a song in OnEum first."
        case .lastSong: return "There is no next song. Playback has ended."
        case .noFavorites: return "No favorites yet."
        case .playlistGone: return "This playlist is no longer in OnEum."
        case .playlistEmpty: return "This playlist is empty."
        case .filesMissing: return "The files of these songs cannot be found."
        case .cannotPlay: return "The song could not be played."
        case .soundTaken: return "A call or another app is using the sound."
        case .noOutput: return "Could not open an audio output device."
        case .stillLoading: return "The song is taking long to load."
        }
    }
}

/// Has the app do what `words` say, and returns what it answered. Throws the problem
/// where it was not done.
@discardableResult
func oneumDo(_ words: String) async throws -> String {
    typealias Waiting = CheckedContinuation<(Int32, String), Never>
    final class Box {
        let waiting: Waiting
        init(_ waiting: Waiting) { self.waiting = waiting }
    }
    guard let ask = OneumProgram.ask else { throw OneumProblem.notReady }
    let (number, answer) = await withCheckedContinuation { (waiting: Waiting) in
        // Given away here and taken back by the answer, of which there is always one.
        let box = Unmanaged.passRetained(Box(waiting)).toOpaque()
        words.withCString { words in
            ask(words, box) { box, number, answer in
                guard let box = box else { return }
                Unmanaged<Box>.fromOpaque(box).takeRetainedValue().waiting
                    .resume(returning: (number, answer.map { String(cString: $0) } ?? ""))
            }
        }
    }
    guard number == 0 else { throw OneumProblem(rawValue: number) ?? .notReady }
    return answer
}

struct PlayPauseIntent: AppIntent {
    static var title: LocalizedStringResource { "Play/Pause" }
    static var description: IntentDescription? {
        IntentDescription("Pauses the music in OnEum, or resumes it.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("toggle")
        return .result()
    }
}

struct NextSongIntent: AppIntent {
    static var title: LocalizedStringResource { "Next Song" }
    static var description: IntentDescription? {
        IntentDescription("Goes to the next song in OnEum.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("next")
        return .result()
    }
}

struct PreviousSongIntent: AppIntent {
    static var title: LocalizedStringResource { "Previous Song" }
    static var description: IntentDescription? {
        IntentDescription("Goes back to the beginning of the song in OnEum, or to the song before.")
    }

    func perform() async throws -> some IntentResult {
        try await oneumDo("previous")
        return .result()
    }
}

// An action that may start sound says so: only then may the app begin to play while it
// is not on screen. The first of these protocols is iOS 16's; the second, from iOS 17,
// is also what has the button of a widget carried out in the app and not in the
// extension.
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension PlayPauseIntent: AudioStartingIntent {}
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension NextSongIntent: AudioStartingIntent {}
@available(iOS, introduced: 16.0, deprecated: 17.0)
extension PreviousSongIntent: AudioStartingIntent {}
@available(iOS 17.0, *)
extension PlayPauseIntent: AudioPlaybackIntent {}
@available(iOS 17.0, *)
extension NextSongIntent: AudioPlaybackIntent {}
@available(iOS 17.0, *)
extension PreviousSongIntent: AudioPlaybackIntent {}

// From iOS 27 the system can be told outright that only the app can do it.
#if compiler(>=6.4)
@available(iOS 27.0, *)
extension PlayPauseIntent {
    static var allowedExecutionTargets: IntentExecutionTargets { .main }
}
@available(iOS 27.0, *)
extension NextSongIntent {
    static var allowedExecutionTargets: IntentExecutionTargets { .main }
}
@available(iOS 27.0, *)
extension PreviousSongIntent {
    static var allowedExecutionTargets: IntentExecutionTargets { .main }
}
#endif
