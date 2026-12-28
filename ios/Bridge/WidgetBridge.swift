// WidgetKit, which tells the system that what the widgets show is out of date, can be
// reached from Swift only. The app is written in Rust: this function is linked into it
// (see build.rs, which compiles it together with ios/Intents, and
// src/platform/ios/widget.rs, which calls it).
import WidgetKit

@_cdecl("oneum_reload_widgets")
public func oneumReloadWidgets() {
    WidgetCenter.shared.reloadAllTimelines()
}
