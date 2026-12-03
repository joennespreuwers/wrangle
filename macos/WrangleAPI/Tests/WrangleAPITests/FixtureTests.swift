// Decodes the event streams recorded from a real daemon
// (api/fixtures/*.jsonl, see crates/wrangle-cli/tests/cli.rs): proof that
// JSON written by the Rust daemon decodes with the generated Swift types.

import Foundation
import XCTest
@testable import WrangleAPI

/// `<repo>/api/fixtures`, found from this file's path (no copies to drift).
private let fixtures = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent()  // WrangleAPITests
    .deletingLastPathComponent()  // Tests
    .deletingLastPathComponent()  // WrangleAPI
    .deletingLastPathComponent()  // macos
    .deletingLastPathComponent()  // repo
    .appendingPathComponent("api/fixtures")

private struct Recording {
    var events: [EventEnvelope] = []
    var detail: JobDetail?
}

private struct DetailLine: Decodable {
    var jobDetail: JobDetail
    enum CodingKeys: String, CodingKey { case jobDetail = "job_detail" }
}

private func loadFixture(_ name: String) throws -> Recording {
    let text = try String(contentsOf: fixtures.appendingPathComponent(name), encoding: .utf8)
    var r = Recording()
    let decoder = JSONDecoder()
    for (n, line) in text.split(separator: "\n").enumerated() {
        let data = Data(line.utf8)
        do {
            if line.hasPrefix("{\"job_detail\"") {
                r.detail = try decoder.decode(DetailLine.self, from: data).jobDetail
            } else {
                r.events.append(try decoder.decode(EventEnvelope.self, from: data))
            }
        } catch {
            XCTFail("\(name):\(n + 1): \(error)")
            throw error
        }
    }
    return r
}

private func unrecognized(_ e: Event) -> Bool {
    if case .unrecognized = e { return true }
    return false
}

final class FixtureTests: XCTestCase {
    func testCleanOffload() throws {
        let r = try loadFixture("clean.jsonl")
        XCTAssertFalse(r.events.contains { unrecognized($0.event) })
        XCTAssertEqual(r.events.map(\.seq), r.events.map(\.seq).sorted())
        guard case .jobFinished(let f)? = r.events.last?.event else {
            return XCTFail("last event: \(String(describing: r.events.last))")
        }
        XCTAssertEqual(f.state, .finished)
        XCTAssertEqual(f.outcome, .verified)
        XCTAssertEqual(f.exitCode, 0)
        let d = try XCTUnwrap(r.detail)
        XCTAssertEqual(d.state, .finished)
        XCTAssertEqual(d.report?.outcome, .verified)
        XCTAssertEqual(d.report?.destinations.count, 2)
        XCTAssertFalse(d.reportsWritten.isEmpty)
        XCTAssert(r.events.contains {
            if case .jobProgress = $0.event { return true }
            return false
        })
    }

    func testFailedFile() throws {
        let r = try loadFixture("failed_file.jsonl")
        XCTAssertFalse(r.events.contains { unrecognized($0.event) })
        XCTAssert(r.events.contains {
            if case .cardNotSafe = $0.event { return true }
            return false
        })
        let d = try XCTUnwrap(r.detail)
        XCTAssertEqual(d.report?.outcome, .failed)
        XCTAssertEqual(d.exitCode, 3)
    }

    func testPausedThenResumed() throws {
        let r = try loadFixture("paused_resumed.jsonl")
        XCTAssertFalse(r.events.contains { unrecognized($0.event) })
        let finished: [EventJobFinished] = r.events.compactMap {
            if case .jobFinished(let f) = $0.event { return f }
            return nil
        }
        XCTAssertEqual(finished.map(\.state), [.paused, .finished])
        XCTAssertEqual(finished.map(\.exitCode), [5, 0])
        XCTAssert(r.events.contains {
            if case .jobState(let s) = $0.event { return s.resumed }
            return false
        })
        XCTAssertEqual(r.detail?.report?.outcome, .verified)
    }

    /// Encoding and decoding again gives the same values.
    func testRoundTrip() throws {
        for name in ["clean.jsonl", "failed_file.jsonl", "paused_resumed.jsonl"] {
            let r = try loadFixture(name)
            let enc = JSONEncoder()
            let dec = JSONDecoder()
            for e in r.events {
                XCTAssertEqual(try dec.decode(EventEnvelope.self, from: enc.encode(e)), e, name)
            }
            let d = try XCTUnwrap(r.detail)
            XCTAssertEqual(try dec.decode(JobDetail.self, from: enc.encode(d)), d, name)
        }
    }

    /// A newer daemon's event types and enum values do not break decoding.
    func testUnknownValuesFromANewerDaemon() throws {
        let dec = JSONDecoder()
        let e = try dec.decode(
            EventEnvelope.self,
            from: Data(#"{"seq":9,"time":1.5,"event":{"type":"job.teleported","job_id":"x"}}"#.utf8))
        XCTAssertEqual(e.event, .unrecognized("job.teleported"))
        XCTAssertEqual(try dec.decode(JobState.self, from: Data(#""levitating""#.utf8)),
                       .unrecognized("levitating"))
    }

    /// A JSON-RPC event notification, as it arrives on the socket.
    func testNotificationEnvelope() throws {
        let text = try String(contentsOf: fixtures.appendingPathComponent("clean.jsonl"), encoding: .utf8)
        let first = try XCTUnwrap(text.split(separator: "\n").first)
        let line = #"{"jsonrpc":"2.0","method":"event","params":"# + first + "}"
        let m = try JSONDecoder().decode(RPCMessage.self, from: Data(line.utf8))
        XCTAssertEqual(m.method, "event")
        XCTAssertNil(m.id)
        XCTAssertEqual(m.params?.seq, try loadFixture("clean.jsonl").events.first?.seq)
    }
}
