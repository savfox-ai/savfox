package ai.savfox.app;

public final class GatewayWebURLTest {
    public static void main(String[] args) {
        String url = "https://example.org:8443/proxy/savfox/";
        if (!url.equals(GatewayWebURL.parse(" " + url + " "))) throw new AssertionError(url);
        String expected = "https://host/a%20b/%E4%B8%AD%E6%96%87/";
        if (!expected.equals(GatewayWebURL.parse("https://host/a%20b/中文/"))
                || !expected.equals(GatewayWebURL.parse(expected))) throw new AssertionError(expected);
        for (String invalid : new String[]{"", "/local", "ws://host/ws", "https://user:secret@host/",
                "https://host/?token=x", "https://host/#token", "https://host:99999/",
                "https://host:0/", "https://host/a b", "https://host/a%", "https://host/a%XZ",
                "https://host/a\nb"}) {
            if (GatewayWebURL.parse(invalid) != null) throw new AssertionError(invalid);
        }
    }
}
