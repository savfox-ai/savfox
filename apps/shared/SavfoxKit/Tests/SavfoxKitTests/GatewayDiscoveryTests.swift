import Foundation
@testable import SavfoxKit
import XCTest

private final class TestBrowser: NetServiceBrowser {
    override func searchForServices(ofType type: String, inDomain domain: String) {}
    override func stop() {}
}

private final class TestService: NetService {
    override var hostName: String? { "test.local." }
    override func resolve(withTimeout timeout: TimeInterval) {}
    override func stop() {}
}

final class GatewayDiscoveryTests: XCTestCase {
    func testStaleCallbacksCannotRestoreRemovedGateways() {
        let subject = GatewayDiscovery()
        let browser = TestBrowser()
        let service = TestService(domain: "local.", type: GatewayDiscovery.serviceType, name: "test", port: 18881)
        subject.startDiscovery(using: browser)
        subject.netServiceBrowser(browser, didFind: service, moreComing: false)
        subject.netServiceDidResolveAddress(service)
        subject.netServiceDidResolveAddress(service)
        XCTAssertEqual(subject.gateways.map { $0.name }, ["test"])

        let removed = TestService(domain: "local.", type: GatewayDiscovery.serviceType, name: "test", port: 18881)
        subject.netServiceBrowser(browser, didRemove: removed, moreComing: false)
        subject.netServiceDidResolveAddress(service)
        XCTAssertTrue(subject.gateways.isEmpty)

        let next = TestBrowser()
        subject.startDiscovery(using: next)
        subject.netServiceBrowser(browser, didFind: service, moreComing: false)
        subject.netServiceDidResolveAddress(service)
        XCTAssertTrue(subject.gateways.isEmpty)
        subject.netServiceBrowser(next, didFind: service, moreComing: false)
        subject.stopDiscovery()
        subject.netServiceDidResolveAddress(service)
        XCTAssertTrue(subject.gateways.isEmpty)
    }
}
