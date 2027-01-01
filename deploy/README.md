# Savfox Gateway Service Installation

## Linux (systemd)

Copy the service file and enable it:

```bash
mkdir -p ~/.config/systemd/user/
cp deploy/savfox-server.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable savfox-server
systemctl --user start savfox-server
```

Check status:

```bash
systemctl --user status savfox-server
journalctl --user -u savfox-server -f
```

## macOS (launchd)

Edit the plist to replace `USER` with your username, then install:

```bash
sed "s/USER/$(whoami)/g" deploy/ai.savfox.server.plist > ~/Library/LaunchAgents/ai.savfox.server.plist
launchctl load ~/Library/LaunchAgents/ai.savfox.server.plist
```

Check status:

```bash
launchctl list | grep savfox
tail -f /tmp/savfox-server.log
```

To stop and unload:

```bash
launchctl unload ~/Library/LaunchAgents/ai.savfox.server.plist
```

## Configuration

Set the gateway token via environment variable or config file:

```bash
# Environment variable
export SAVFOX_SERVER_TOKEN=your-secret-token

# Or in ~/.savfox/config.toml
[server]
token = "your-secret-token"
port = 18881
```
