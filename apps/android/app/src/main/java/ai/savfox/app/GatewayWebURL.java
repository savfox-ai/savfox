package ai.savfox.app;

import java.net.URI;

final class GatewayWebURL {
    private GatewayWebURL() {}

    static String parse(String address) {
        try {
            // Do not silently strip pasted controls at either end of the address.
            for (int i = 0; i < address.length(); ++i) {
                if (Character.isISOControl(address.charAt(i))) return null;
            }
            URI uri = URI.create(address.trim());
            String scheme = uri.getScheme();
            if (!"https".equalsIgnoreCase(scheme) && !"http".equalsIgnoreCase(scheme)) return null;
            if (uri.getHost() == null || uri.getUserInfo() != null || uri.getRawQuery() != null
                    || uri.getRawFragment() != null || uri.getPort() == 0 || uri.getPort() > 65535) return null;
            return uri.toASCIIString();
        } catch (IllegalArgumentException invalid) {
            return null;
        }
    }
}
