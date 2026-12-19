import Foundation

/// A thread to open, from an `orbit://thread/<environment>/<thread>` URL.
struct ThreadLink: Equatable, Sendable {
    let environmentId: String
    let threadId: String

    init(environmentId: String, threadId: String) {
        self.environmentId = environmentId
        self.threadId = threadId
    }

    /// `orbit://thread/<environment>/<thread>`, the older `conn://thread/<environment>/<thread>`,
    /// or the agents' `t3-thread://v2/<environment>/<thread>`. The older forms stay readable for
    /// links already written in messages and notes.
    init?(url: URL) {
        guard ((url.scheme == "orbit" || url.scheme == "conn") && url.host() == "thread")
            || (url.scheme == "t3-thread" && url.host() == "v2") else { return nil }
        let parts = url.pathComponents.filter { $0 != "/" }
        guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else { return nil }
        environmentId = parts[0]
        threadId = parts[1]
    }
}
