# Savfox 桌面版

Windows 可使用安装程序为当前用户或所有用户安装。使用便携版时，将桌面便携包解压到可写目录，保持 `savfox-desktop` 和 `savfox-server` 位于同一目录，启动 `savfox-desktop`。Windows x64 上两个文件都带有 `.exe` 后缀，需要 WebView2。macOS 支持 Intel 和 Apple 芯片。Linux x64 需要 GTK 3 和 WebKitGTK 4.1。

浏览器和 Desktop 共享 `savfox-ui`。Desktop 使用 `savfox-server-manager` 管理进程，并负责自动更新。独立发行包、Desktop 便携包和 Windows 安装程序统一使用 `savfox-server`。Windows 服务名为 `SavfoxServer`。

## 连接和后台服务

打开 Desktop 时，先检查本机 `127.0.0.1:18881`。已有 Gateway 就直接连接，未监听时默认拉起独立后台进程。端口被其他程序占用时，请在 **系统配置 → 本地服务** 修改端口。也可以按 **Ctrl + 逗号**（macOS 用 Command）打开面板。网关离线时仍可管理服务、查看日志和更新桌面版。

- 用户后台进程沿用本机 Savfox 配置和会话。默认关闭窗口后继续运行，异常退出后最多连续重试四次。可切换自动启动、退出时保留、崩溃恢复和 Windows 登录启动。停止服务后可以改端口和监听范围。局域网访问默认关闭，启用会监听所有 IPv4 网卡，请只在可信网络使用。
- 本机服务通过随机挑战证明持有相同的网关令牌后才会自动登录。旧版或使用自定义凭据的 Gateway 可能需要手动登录。填写 HTTPS 远程地址并保存后点击 **进入工作区**；以后启动 Desktop 时会跳过本地拉起。清空地址即可恢复本机连接。外部进程和远程服务不会随 Desktop 停止或更新。
- 本机设置保存于应用数据目录的 `Savfox Desktop/server.json`，日志为同目录的 `server.log`。后台托管不依赖浏览器窗口，也不使用 CLI 的登录计划任务。

### Windows 系统服务

使用安装器为所有用户安装到默认的 `Program Files\Savfox Desktop`，先停掉用户后台服务，关闭登录启动并保存，再选择 **安装并启动** 并确认管理员授权。系统服务 `SavfoxServer` 由 Windows 服务控制管理器自动启动，不需要用户登录。使用独立的虚拟服务账户，配置和会话位于 `%ProgramData%\SavfoxServer\home`，需要单独配置模型凭据。移除服务保留数据。要更改服务端口、监听范围或异常恢复选项，请先移除服务，更改并保存后重新安装。

## 更新

在 **系统配置 → 桌面应用更新** 打开设置，也可以在命令面板搜索 **桌面应用更新**。默认启动时检查 GitHub 最新稳定版，之后每 24 小时检查一次。可选仅手动、每 6 小时、每天或每周。自动下载默认关闭。偏好会立即保存到本机应用数据目录下的 `Savfox Desktop/updates.json`。

选择 **立即检查**，发现新版本后点击 **下载更新**。离开页面后下载继续。并行连接数可选 1 至 20，默认 5。服务器忽略分段请求时自动使用单连接。取消下载会丢弃未完成的数据。下载完成后，保存工作并点击 **重启更新**。应用再次校验更新包，停止本安装管理的后台进程，自动更新两个程序并重新启动。安装器替换程序前会停止对应的 Windows 服务，结束时仅恢复原先运行的服务。自动下载不会自行重启。

Windows 安装版会沿用原安装目录和安装范围。所有用户安装及受保护目录使用本机用户缓存中的安装程序，Windows 可能要求管理员确认。即使取消授权，辅助进程也会以原用户身份重新打开桌面版。Windows 发布清单与 GitHub 提供的文件大小和 SHA-256 必须一致。

便携版需要可写目录。辅助进程保留两个旧程序的备份，直到新版本完成启动验证（原先运行的本机受管 Gateway 需要重新连接）。替换或启动失败时会恢复旧版并重新打开。

## 开发

完成[工作区准备](../../CONTRIBUTING.md#setup)和[前端构建准备](../en/gateway/web-build-release.md)后，执行 `just desktop`。Ubuntu 需先安装 `libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev`。使用 `cargo test --locked -p savfox-desktop --features desktop` 运行更新测试，网络测试仅使用本地服务。
