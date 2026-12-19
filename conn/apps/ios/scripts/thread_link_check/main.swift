// Exercises Conn/ThreadLink.swift on its own, without DesignKit or the app target:
//
//     xcrun swiftc -swift-version 6 ../../Conn/ThreadLink.swift main.swift -o thread-link-check
//
// test_thread_link.py builds and runs it; it exits non-zero on the first failing case.
import Foundation

/// Why `text` does not parse to `expected`, or nil when it does.
func mismatch(_ text: String, _ expected: ThreadLink?) -> String? {
    guard let url = URL(string: text) else { return "\(text): not a URL" }
    let actual = ThreadLink(url: url)
    return actual == expected
        ? nil : "\(text): got \(String(describing: actual)), want \(String(describing: expected))"
}

var failures: [String] = []
@MainActor func expect(_ text: String, _ expected: ThreadLink?) {
    if let failure = mismatch(text, expected) { failures.append(failure) }
}

let thread = ThreadLink(environmentId: "env-1", threadId: "thread-2")

// The current form, and the older forms that stay readable.
expect("orbit://thread/env-1/thread-2", thread)
expect("conn://thread/env-1/thread-2", thread)
expect("t3-thread://v2/env-1/thread-2", thread)

// A task agent's link names its task, agent and attempt in the query, in either spelling.
let agent = ThreadLink(environmentId: "env-1", threadId: "thread-2", taskId: 42, agentId: 7, attemptId: 3)
expect("orbit://thread/env-1/thread-2?taskId=42&agentId=7&attemptId=3", agent)
expect("conn://thread/env-1/thread-2?task_id=42&agent_id=7&attempt_id=3", agent)
expect("t3-thread://v2/env-1/thread-2?taskId=42&agent_id=7&attemptId=3", agent)
expect("orbit://thread/env-1/thread-2?taskId=42", ThreadLink(environmentId: "env-1", threadId: "thread-2", taskId: 42))
// Unrelated query keys leave a bare link bare.
expect("orbit://thread/env-1/thread-2?from=chat", thread)

// An unreadable task identity is refused, never opened as a bare link that skips Hub.
for text in [
    "orbit://thread/env-1/thread-2?taskId=0", "orbit://thread/env-1/thread-2?taskId=-4",
    "orbit://thread/env-1/thread-2?taskId=abc", "orbit://thread/env-1/thread-2?taskId=",
    "orbit://thread/env-1/thread-2?taskId", "orbit://thread/env-1/thread-2?taskId=1&task_id=2",
    "orbit://thread/env-1/thread-2?taskId=1&agentId=x", "conn://thread/env-1/thread-2?attempt_id=1.5",
] {
    expect(text, nil)
}

// Malformed paths, other hosts and other schemes.
for text in [
    "orbit://thread/env-1", "orbit://thread/env-1/thread-2/extra", "orbit://thread//thread-2",
    "orbit://thread/", "orbit://other/env-1/thread-2", "orbit-dev://thread/env-1/thread-2",
    "conn://thread/env-1", "conn://thread/env-1/thread-2/extra", "conn://thread//thread-2",
    "conn://other/env-1/thread-2", "t3-thread://v1/env-1/thread-2", "t3-thread://v2/env-1",
    "https://thread/env-1/thread-2",
] {
    expect(text, nil)
}

if failures.isEmpty {
    print("thread-link-check: ok")
} else {
    for failure in failures { print("thread-link-check: \(failure)") }
    exit(1)
}
