package ai.savfox.app;

public final class GatewayWebURLTest {
    public static void main(String[] args) {
        String url = "https://example.org:8443/proxy/savfox/";
        if (!url.equals(GatewayWebURL.parse(" " + url + " "))) throw new AssertionError(url);
        for (String invalid : new String[]{"", "/local", "ws://host/ws", "https://user:secret@host/",
                "https://host/?token=x", "https://host/#token", "https://host:99999/"}) {
            if (GatewayWebURL.parse(invalid) != null) throw new AssertionError(invalid);
        }
    }
}
