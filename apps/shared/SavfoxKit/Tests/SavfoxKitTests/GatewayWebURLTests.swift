import SavfoxKit
import XCTest

final class GatewayWebURLTests: XCTestCase {
    func testPreservesReverseProxyPath() {
        let url = "https://example.org:8443/proxy/savfox/"
        XCTAssertEqual(GatewayWebURL.parse(" " + url + " ")?.absoluteString, url)
    }

    func testEncodedAndUnicodeProxyPaths() {
        let expected = "https://host/a%20b/%E4%B8%AD%E6%96%87/"
        XCTAssertEqual(GatewayWebURL.parse("https://host/a%20b/中文/")?.absoluteString, expected)
        XCTAssertEqual(GatewayWebURL.parse(expected)?.absoluteString, expected)
    }

    func testRejectsInvalidAddressesAndCredentials() {
        for value in ["", "/local", "ws://host/ws", "https://user:secret@host/", "https://host/?token=x", "https://host/#token", "https://host:99999/",
                      "https://host:0/", "https://host/a b", "https://host/a%", "https://host/a%XZ",
                      "https://host/a\nb"] {
            XCTAssertNil(GatewayWebURL.parse(value), value)
        }
    }
}
