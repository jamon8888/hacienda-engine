import Foundation
import XCTest
import Hacienda

final class JSONValueTests: XCTestCase {
  func testRoundTripsNestedJSONValues() throws {
    let value: JSONValue = .object([
      "items": .array([.null, .bool(true), .number(42), .string("token")]),
    ])

    let encoded = try JSONEncoder().encode(value)
    XCTAssertEqual(try JSONDecoder().decode(JSONValue.self, from: encoded), value)
  }
}
