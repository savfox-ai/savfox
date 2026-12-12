import SavfoxKit
import XCTest

final class GatewayWebURLTests: XCTestCase {
    func testPreservesReverseProxyPath() {
        let url = "https://example.org:8443/proxy/savfox/"
        XCTAssertEqual(GatewayWebURL.parse(" " + url + " ")?.absoluteString, url)
    }

    func testRejectsInvalidAddressesAndCredentials() {
        for value in ["", "/local", "ws://host/ws", "https://user:secret@host/", "https://host/?token=x", "https://host/#token", "https://host:99999/"] {
            XCTAssertNil(GatewayWebURL.parse(value), value)
        }
    }
}
