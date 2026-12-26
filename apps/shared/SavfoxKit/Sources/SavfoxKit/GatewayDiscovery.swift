import Foundation

public struct DiscoveredGateway {
    public let name: String
    public let host: String
    public let port: Int
    public let version: String?
}

/// Discovers Savfox gateways on the local network via Bonjour/mDNS.
public class GatewayDiscovery: NSObject, NetServiceBrowserDelegate, NetServiceDelegate {

    /// Bonjour service type for Savfox gateways.
    public static let serviceType = "_savfox-gw._tcp."

    /// Discovered gateways.
    public private(set) var gateways: [DiscoveredGateway] = []

    /// Delegate for discovery events.
    public weak var delegate: GatewayDiscoveryDelegate?

    /// Net service browser.
    private var browser: NetServiceBrowser?

    /// Services being resolved.
    private var services: [NetService] = []

    // MARK: - Discovery

    /// Start searching for gateways on the local network.
    public func startDiscovery() {
        startDiscovery(using: NetServiceBrowser())
    }

    func startDiscovery(using browser: NetServiceBrowser) {
        stopDiscovery()
        gateways.removeAll()
        self.browser = browser
        browser.delegate = self
        browser.searchForServices(ofType: GatewayDiscovery.serviceType, inDomain: "local.")
    }

    /// Stop searching.
    public func stopDiscovery() {
        browser?.delegate = nil
        browser?.stop()
        browser = nil
        for service in services {
            service.delegate = nil
            service.stop()
        }
        services.removeAll()
    }

    // MARK: - NetServiceBrowserDelegate

    public func netServiceBrowser(_ browser: NetServiceBrowser, didFind service: NetService, moreComing: Bool) {
        guard browser === self.browser, !services.contains(service) else { return }
        services.append(service)
        service.delegate = self
        service.resolve(withTimeout: 5.0)
    }

    public func netServiceBrowser(_ browser: NetServiceBrowser, didRemove service: NetService, moreComing: Bool) {
        guard browser === self.browser, let index = services.firstIndex(of: service) else { return }
        let removed = services.remove(at: index)
        removed.delegate = nil
        removed.stop()
        gateways.removeAll { $0.name == service.name }
        delegate?.gatewayDiscovery(self, didUpdateGateways: gateways)
    }

    // MARK: - NetServiceDelegate

    public func netServiceDidResolveAddress(_ sender: NetService) {
        guard services.contains(where: { $0 === sender }),
              let host = sender.hostName else { return }

        let gateway = DiscoveredGateway(
            name: sender.name,
            host: host,
            port: sender.port,
            version: nil
        )

        if let index = gateways.firstIndex(where: { $0.name == sender.name }) {
            gateways[index] = gateway
        } else {
            gateways.append(gateway)
            delegate?.gatewayDiscovery(self, didDiscover: gateway)
        }
        delegate?.gatewayDiscovery(self, didUpdateGateways: gateways)
    }
}

/// Delegate for gateway discovery events.
public protocol GatewayDiscoveryDelegate: AnyObject {
    func gatewayDiscovery(_ discovery: GatewayDiscovery, didDiscover gateway: DiscoveredGateway)
    func gatewayDiscovery(_ discovery: GatewayDiscovery, didUpdateGateways gateways: [DiscoveredGateway])
}
