# Savfox 桌面版

Windows 可使用安装程序为当前用户或所有用户安装。使用便携版时，将桌面便携包解压到可写目录，保持 `savfox-desktop` 和 `savfox-gateway` 位于同一目录，启动 `savfox-desktop`。Windows x64 上两个文件都带有 `.exe` 后缀，需要 WebView2。macOS 支持 Intel 和 Apple 芯片。Linux x64 需要 GTK 3 和 WebKitGTK 4.1。

桌面版通过 Tao/Wry 原生窗口加载 Glory/Sapid 界面，自动启动仅监听本机的 Gateway，使用本地 Savfox 配置和会话。每次启动都会生成新的临时令牌。关闭窗口时会退出对应的 Gateway。浏览器端继续使用原有的连接和认证设置。

## 更新

在 **系统配置 → 桌面应用更新** 打开设置，也可以在命令面板搜索 **桌面应用更新**。默认启动时检查 GitHub 最新稳定版，之后每 24 小时检查一次。可选仅手动、每 6 小时、每天或每周。自动下载默认关闭。偏好会立即保存到本机应用数据目录下的 `Savfox Desktop/updates.json`。

选择 **立即检查**，发现新版本后点击 **下载更新**。离开页面后下载继续。并行连接数可选 1 至 20，默认 5。服务器忽略分段请求时自动使用单连接。取消下载会丢弃未完成的数据。下载完成后，保存工作并点击 **重启更新**。应用再次校验更新包，关闭本地 Gateway，自动更新两个程序并重新启动。自动下载不会自行重启。

Windows 安装版会沿用原安装目录和安装范围。所有用户安装及受保护目录使用本机用户缓存中的安装程序，Windows 可能要求管理员确认。即使取消授权，辅助进程也会以原用户身份重新打开桌面版。Windows 发布清单与 GitHub 提供的文件大小和 SHA-256 必须一致。

便携版需要可写目录。辅助进程保留两个旧程序的备份，直到新窗口成功连接本地 Gateway。替换或启动失败时会恢复旧版并重新打开。

## 开发

完成[工作区准备](../../CONTRIBUTING.md#setup)和[前端构建准备](../en/gateway/web-build-release.md)后，执行 `just desktop`。Ubuntu 需先安装 `libwebkit2gtk-4.1-dev libgtk-3-dev libxdo-dev`。使用 `cargo test --locked -p savfox-desktop --features desktop` 运行更新测试，网络测试仅使用本地服务。
