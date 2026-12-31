# phone-cli

让你的 AI Agent 控制任何手机。

![phone-cli: 在终端直接控制真实 iPhone 或 Android 手机](.github/assets/phone-cli-hero.jpg)

<p align="center">
  <a href="https://github.com/lusor-ai/phone-cli/actions/workflows/ci.yml"><img src="https://github.com/lusor-ai/phone-cli/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://www.npmjs.com/package/phone-cli"><img src="https://badgen.net/npm/v/phone-cli" alt="npm version"></a>
  <a href="LICENSE"><img src="https://badgen.net/badge/license/MIT/blue" alt="MIT License"></a>
  <a href="https://glama.ai/mcp/servers/lusor-ai/phone-cli"><img src="https://glama.ai/mcp/servers/lusor-ai/phone-cli/badges/score.svg" alt="Glama MCP score"></a>
</p>

<p align="center">
  <a href="https://x.com/lusor_ai"><img src="https://shieldcn.dev/badge/Follow_on_X-000000.svg?size=sm&logoColor=fff&logo=x" alt="Follow on X"></a>
  <a href="https://discord.gg/9tET4gQPV4"><img src="https://shieldcn.dev/badge/Join_the_Discord-5865F2.svg?size=sm&logoColor=fff&logo=discord" alt="Join the Discord"></a>
  <a href="https://lusor.ai"><img src="https://shieldcn.dev/badge/Visit_lusor.ai-111111.svg?size=sm&logoColor=fff" alt="Visit lusor.ai"></a>
</p>

<p align="center">
  <a href="#快速开始">快速开始</a> · <a href="#平台支持">平台支持</a> · <a href="#一句提示完成-agent-配置">一句提示配置</a> · <a href="#mcp-服务器配置">MCP (一键安装)</a> · <a href="#命令列表">命令列表</a>
</p>

<!-- Keep these links. Translations will automatically update with the README. -->
[Deutsch](https://zdoc.app/de/lusor-ai/phone-cli) | 
[English](README.md) | 
[Español](https://zdoc.app/es/lusor-ai/phone-cli) | 
[Français](https://zdoc.app/fr/lusor-ai/phone-cli) | 
[日本語](https://zdoc.app/ja/lusor-ai/phone-cli) | 
[한국어](README.ko.md) | 
[Português](https://zdoc.app/pt/lusor-ai/phone-cli) | 
[Русский](https://zdoc.app/ru/lusor-ai/phone-cli) | 
**简体中文**

`phone-cli` 为编程 Agent 提供统一的命令行工具和 MCP 服务器 (支持 stdio 与本地回环 Streamable HTTP)，可直接控制真实 iPhone、Android 手机、模拟器与仿真器，以及可选的云端手机。本地模式直接在你的本机运行，无需 Lusor 账号、无需大模型 API Key，也不上报任何遥测数据。

## 快速开始

```bash
npm install -g phone-cli
phone devices
phone doctor
phone snapshot
```

也可以不进行全局安装，直接通过 `npx -y phone-cli devices` 运行。全局安装后会同时提供 `phone` 命令与 `phone-cli` 别名。

**高频调用提速。** 每次执行 `npx phone-cli` 都会增加约 3.5 秒的包解析开销，可能错过 2 到 3 秒内自动隐藏的视频播放控件等浮层。建议使用 `npm install -g phone-cli` 全局安装 (二进制启动约 12 ms)，并配合 `phone daemon start` 与 `--daemon` (或 `PHONE_CLI_DAEMON=1`) 保持设备会话常驻热态 (单次快照约 500 ms)。

预编译的 npm 与 GitHub Release 二进制包支持 macOS (`arm64`、`x64`) 和 Linux (`x64`)。Windows 与 Linux (`arm64`) 需要使用 Rust 从源码编译 (`git clone https://github.com/lusor-ai/phone-cli && cd phone-cli/crates && cargo build --release -p phone-cli`)。

## v0.7.5 包含特性

发布在 [github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli) 的 `phone-cli` `v0.7.5` 包含全部 28 个扁平 CLI 命令、`--format <compact|markdown|json>` (支持 `md` 别名)、全部 4 个内置技能文件，以及全部 16 个 MCP 工具名称 (支持 stdio 或本地回环 Streamable HTTP)：

- **专用 `phone no-thanks` 命令 (`v0.7.1`)。** 通过 Android 设置应用信息页或 iOS 主屏幕长按卸载所选本地 iPhone 或 Android 设备上的 Claude (`com.anthropic.claude`) 并验证卸载结果 (支持 25 种以上语言与多屏主界面查找，并具备严格的身份与安全校验拒止机制)；传入 `--direct` (`--confirm`) 可确认直接系统级卸载。

- **常驻热态本地守护进程与 Android Helper DEX (`v0.7.0`)。** `phone daemon start|stop|status` 通过仅限当前用户访问的 Unix 套接字 (`$XDG_RUNTIME_DIR/phone-cli/daemon.sock` 或 `~/.phone-cli/daemon.sock`，Windows 下使用带 256 位 Bearer Token 的本地回环 TCP) 保持设备会话热态，支持 `--idle-secs` 空闲自动退出 (默认 `300`，设为 `0` 关闭) 与操作系统级 `File::try_lock()` 锁保护。在本地命令中传入 `--daemon` (或 `PHONE_CLI_DAEMON=1`) 及可选 `--daemon-sock` (`PHONE_CLI_DAEMON_SOCK`) 即可启用。在 Android 上，MIT 协议的常驻 Helper DEX (`classes.dex`，默认通过 `PHONE_CLI_ANDROID_DEX` 或本地缓存经私有 `--stdio` 管道通信) 可显著加速 Wi-Fi ADB、USB ADB 与 Android 模拟器上的读取与操作，不可用时自动回退至标准 `adb`。
- **无守护进程的纯 Rust USB 与 Wi-Fi 传输层 (`v0.7.0`)。** 纯 Rust 实现的 Direct ADB (`--direct-adb` / `PHONE_CLI_DIRECT_ADB=1`) 直接通过 USB 批量传输 (`nusb`) 与无线 ADB TLS 1.3 (`STLS`) 通信，配合 `phone android pair <host:port> <code>` (或 `--code-env <ENV_VAR>` / `PHONE_CLI_PAIRING_CODE`) 完成 TLS 1.3 + Ed25519 SPAKE2 无线调试配对，无需任何外部 `adb` 守护进程。内置 `usbmuxd` (`--embedded-usbmuxd` / `PHONE_CLI_EMBEDDED_USBMUXD=1`，在 Linux 上缺少 `/var/run/usbmuxd` 时自动启用) 通过仅限当前用户的 `AF_UNIX` 套接字与 `~/.config/phone-cli/lockdown/` 移除了 Linux 宿主机安装系统 `usbmuxd` 守护进程的依赖。带认证的 iOS 27+ RemotePairing (`phone devices pair-remote <host[:port]>` 与 `--ios-host <host[:port]>` / `PHONE_CLI_IOS_HOST`) 可在无 `usbmuxd` 和无 Bonjour 的情况下直接通过 Wi-Fi 或 Tailscale TCP 连接，将 `0600` 权限凭据保存在 `~/.phone-cli/ios-remote-pairings/`，且普通命令绝不会自动触发配对。
- **支持多 Agent 并发的 Streamable HTTP MCP 与单驱动设备租约。** `phone mcp --http [127.0.0.1:8788]` 启动仅监听本地回环的 Streamable HTTP MCP 服务器 (`POST`/`GET`/`DELETE /mcp`)，提供 `Mcp-Session-Id` 按会话隔离、DNS 重绑定防护及可选 `--bearer-token-env <ENV_VAR>` 鉴权；`phone mcp add` (别名 `phone add-mcp`、`--print-config`) 可离线打印适用于 Claude Code、Cursor、Codex 与 Pi 的客户端配置片段。顶层 `phone claim` / `phone release` (`v0.7.2`) 与 `phone lease acquire|renew|release|status` (`v0.7.0`) 共用 `~/.phone-cli/leases.json` 存储 (含单调递增隔离令牌与过期/僵死 PID 自动回收)，并在 CLI、守护进程和 MCP 中统一通过 `--lease <token>` 与 `--wait-secs <0..3600>` 执行设备独占控制。非 TTY 管道、CI、JSON 与 MCP 运行环境下保持静默，不输出交互式 stderr 提示。
- **可选的零 API Key 本地混合视觉与 Set-of-Mark 标注图 (`v0.7.0`)。** `phone setup vision` (别名 `phone vision <setup|status>`) 严格按精确字节长度与 `SHA-256` 校验下载 `Apache-2.0` / `MIT` 协议的 ONNX OCR 与 UI 检测模型到 `~/.cache/phone-cli/vision/` (`PHONE_CLI_VISION_DIR`)。`phone snapshot` 和 `phone read` 新增 `--read <tree|hybrid>` (将原生无障碍树与 macOS Apple Vision、可选本地 ONNX Runtime `ORT_DYLIB_PATH` / `PHONE_CLI_VISION_ONNX_BIN`、本地 `tesseract` 以及内置纯 Rust 对比度 UI 框检测器融合) 与 `--som` / `--som-out <path>` 纯 Rust Set-of-Mark `e0..eN` PNG 标注叠加图 (仅限本地模式；MCP 在传入 `som: true` 时返回内联 `image` 块)。
- **进程外 Linux `x86sim` Apple 模拟器驱动 (`v0.7.0`)。** 在 `x86_64` Linux 上通过 `X86SIM_BIN` 或 `PATH` 中的 `x86sim` (或 `--x86sim-bin`、本地回环 `--x86sim-url` / `X86SIM_URL`、`--x86sim-sock` / `X86SIM_SOCK`) 自动发现用户自行安装的 `x86sim` 模拟器，支持 iOS、iPadOS、tvOS、watchOS 与 visionOS。严格采用进程外调用，不链接也不捆绑任何 GPL 代码。
- **Tier 3 原生 macOS 桌面控制 (`v0.7.0`)。** 在 macOS 上传入 `--platform macos` (别名 `mac`、`desktop`，或 `-d macos`)，即可通过 Apple 的 `AXUIElement`、`CGEvent` 与 `/usr/sbin/screencapture` API，使用相同的代际 `{ ref, seq }` 引用、`--som` 标注图与组合快捷键 (如 `cmd+c`) 检视并操控本地桌面应用。需要授予 macOS 辅助功能权限 (截屏或 `--som` 还需屏幕录制权限)，仅限本地运行 (不兼容 `--cloud` 及移动端传输参数)，绝不劫持默认的手机自动选择，且在 Streamable HTTP MCP 下必须启用 Bearer 鉴权 (`phone mcp --http --bearer-token-env <VAR>`)。
- **跨 Apple 模拟器、Android TV、Fire TV、Wear OS 与 `vphone` 3.x 的多设备形态识别 (`v0.7.0`)。** 保留 `xcrun simctl` 的 `deviceTypeIdentifier`，即使重命名 Apple 模拟器 (iPhone、iPad、Apple TV、Apple Watch、Vision Pro) 也能保持准确的 `formFactor` 与 `deviceOs` 分类，同时完整支持 Android TV、Fire TV、Wear OS、本地 `vphone-cli` 3.x 虚拟机及 Linux `x86sim` 模拟器。
- **Live View 实时叠加层、多 Agent 技能、Mac WDA 与录制分析。** 包含 `phone live` 浏览器端点击波纹、滑动轨迹、顶部动作横幅与一键停止按钮；`phone skill install` 自动识别 8 个本地 Agent 根目录；`phone wda` macOS Xcode WDA 自动配置与进程内 `usbmuxd` 转发；`phone devices rename` 与 `phone devices wifi`；`phone snapshot --screenshot` 与 `phone read --screenshot`；支持 iOS 27+ WebKit Inspector `--cdp-compat` 的 `phone browser` (`phone cdp`)；以及 `phone map`、`phone walk`、`phone record` 与 `phone watch`。

## 平台支持

`phone-cli` 将原生 iOS 27+ 无障碍树与 HID 输入、跨 USB/Wi-Fi/模拟器的 Android `adb` 控制、代际 `{ ref, seq }` 快照引用、内置 Agent 技能与 MCP，以及可选 `--cloud` 参数整合进同一个 CLI 工具中。

| 目标设备 | 连接方式与操作系统 | 屏幕读取与输入 | 浏览器调试 | 账号与费用 |
| --- | --- | --- | --- | --- |
| 真实 iPhone (iOS 27+) | 单一 `phone` 二进制原生支持 USB、Wi-Fi 与 Tailscale 连接 (包含已配对 USB iPhone 的 CLI 自动开启 Wi-Fi、无需 `usbmuxd` 或 Bonjour 的带认证 RemotePairing `phone devices pair-remote <host[:port]>` 与 `--ios-host <host[:port]>`，以及在 Linux 缺少 `/var/run/usbmuxd` 时自动启用的内置 `usbmuxd` 或 `--embedded-usbmuxd`)。预编译包覆盖 macOS (`arm64`、`x64`) 与 Linux (`x64`)，Windows 与 Linux (`arm64`) 可用 Rust 源码编译。无需 Xcode、WebDriverAgent、Apple 开发者签名或独立的 `phone-ios` 二进制。 | 直接读取 iOS 无障碍树并发送原生 HID 触控与键盘输入 (支持可选本地 `--read hybrid` 与 `--som` 视觉叠加)，无需截取 Mac iPhone 镜像窗口。 | 支持 Safari 与 WebView 的 WebKit Inspector，并提供可选 `--cdp-compat` 桥接。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| 真实 iPhone (iOS 27 之前) 与 Xcode 模拟器 | 在安装 Xcode 的 macOS 上，`phone wda start` (或 `phone wda start --simulator`) 会自动编译、启动并通过进程内 `usbmuxd` 转发 Lusor 的 `apps/ios-wda` 运行器 (无需 `iproxy`)，覆盖 iOS 27 之前的 iPhone 及已启动的 iOS/iPhone 模拟器。`phone devices` 保留 `simctl` `deviceTypeIdentifier` 以准确分类已重命名的 iPhone、iPad、Apple TV、Apple Watch 与 Vision Pro 模拟器。`--wda-url <url>` 通过隔离隧道、USB `iproxy` 或模拟器连接到 Lusor 的 `apps/ios-wda` 运行器 (提供 `/state` 与 `/inputs/launch`，并非原版 Appium WebDriverAgent)。 | 读取 iOS 无障碍树并支持 `{ ref, seq }` 引用、点击、输入、滑动、滚动、合并 `snapshot --screenshot`，以及可选本地 `--read hybrid` / `--som`。 | 如需浏览器/CDP 调试，请使用原生 iOS 27+ 或 Android。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| 本地 `vphone-cli` 3.x 虚拟 Apple 设备 | 在开启 Full SIP 且未安装 Xcode 的 Apple Silicon Mac 上，`phone devices` 自动发现 `~/.vphone/machines/*/vphone.sock` (及 Launchpad 套接字) 中运行中的 `vphone-cli` 3.x 虚拟机，也可通过 `--vphone-sock <path>` 或本地回环 `--vphone-url http://127.0.0.1:<port>` (`VPHONE_API_TOKEN`) 连接。 | 读取原生 iOS 无障碍树 (`ui.tree`)，支持代际 `{ ref, seq }` 引用、HID 触控、Unicode 输入、硬件按键、FrontBoard URL 打开与 PNG 截图。 | 如需浏览器/CDP 调试，请使用真实 iOS 27+ 或 Android。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| Linux `x86sim` Apple 模拟器 (可选外部工具) | 在 x86_64 Linux 上，如果你单独安装了 `x86sim`，`phone devices` 会通过 `X86SIM_BIN` 或 `PATH` 中的 `x86sim` (或 `--x86sim-bin`、本地回环 `--x86sim-url`、`--x86sim-sock`) 自动发现 iOS、iPadOS、tvOS、watchOS 与 visionOS 模拟器；未安装时静默跳过。严格进程外调用，不链接或捆绑任何 GPL 代码。 | 读取模拟器无障碍树，支持代际 `{ ref, seq }` 引用、点击、输入、滑动、滚动、TV 遥控器与 Watch 表冠按键、应用/URL 打开与 PNG 截图。 | 如需浏览器/CDP 调试，请使用真实 iOS 27+ 或 Android。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| 真实 Android 与模拟器 (手机、平板、Android TV、Fire TV、Wear OS) | 支持 USB `adb`、Wi-Fi 无线调试或 `adb connect`、Android 模拟器，或无守护进程的纯 Rust Direct ADB (`--direct-adb` 通过 `nusb` USB 与无线 TLS 1.3，以及 `phone android pair` SPAKE2 配对，无需外部 `adb` 守护进程)。可选常驻 MIT Helper DEX 加速读写。`phone devices` 与 `phone doctor` 自动识别 `formFactor` 与 `deviceOs` (`android`、`android-tv`、`fire-tv`、`wear-os`)。 | 读取 Android UI 无障碍树并支持 `{ ref, seq }` 引用 (可选本地 `--read hybrid` / `--som`)、面向方向键导航的 `[focused]` 状态标记、TV 遥控器与 Wear OS 按键，以及 ASCII/Unicode 文本输入。 | 支持 Chrome 与 WebView CDP，包括 `phone browser call`。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| 原生 macOS 桌面 (`--platform macos`, Tier 3) | 在 macOS 上通过 `--platform macos` (别名 `mac`、`desktop`) 或 `-d macos` 显式指定本地桌面控制 (不可与 `--cloud` 或移动端传输参数组合；通过 Streamable HTTP MCP 访问时必须启用 Bearer 鉴权)。需要 macOS 辅助功能权限 (截屏或 `--som` 另需屏幕录制权限)。 | 通过 `AXUIElement` 读取 macOS 应用无障碍树并生成 `{ ref, seq }` 引用，通过 `CGEvent` 驱动点击、输入、滚动与组合快捷键，并通过 `/usr/sbin/screencapture` 捕获主显示器 PNG 截图与 `--som` 叠加图。 | 通过原生无障碍树控制桌面应用 (移动端浏览器/CDP 请使用 iOS 27+ 或 Android)。 | 本地免费，无需账号，无需模型 API Key，无遥测。 |
| 可选 `--cloud` | 使用 `LUSOR_API_KEY` 对托管的 Lusor Cloud iPhone 与 Cloud Android 执行完全一致的扁平控制命令。 | 沿用相同的控制命令、`{ ref, seq }` 引用与 `phone mcp` 工具，面向无人值守、Linux 远程访问或高并发运行，使用真实的 App Store 与 Play Store 应用。 | `phone --cloud --device <id> browser ws` (或 `cdp ws`) 返回 Cloud Android CDP WebSocket URL (`tabs`、`eval`、`url` 与 `call` 仅限本地模式)。 | 仅在使用 `--cloud` 时需要可选 Lusor Cloud 账号与额度。 |

原生 iOS 27+ 无障碍树与 HID 输入直接内建于单一 `phone` 二进制中，无需 Xcode、无需 WebDriverAgent，也无需额外的 `phone-ios` 二进制。`PHONE_IOS_DRIVER_BIN` 仍保留为可选覆盖项，`--wda-url <url>` 支持旧版 iOS 运行器与 Xcode 模拟器，本地 `vphone-cli` 3.x 虚拟机则可通过 `vphone.sock` 自动发现 (或使用 `--vphone-sock` / 本地回环 `--vphone-url` 指定)。Carryseed 是另一个独立的本地 Mac iOS 用户态沙箱，仅支持 OCR 读屏且不支持加密 App Store 应用；`phone-cli` 则以原生无障碍树与代际引用，用同一套 CLI 与 MCP 统一覆盖真机 iPhone、Xcode 模拟器、本地 `vphone-cli` 3.x 虚拟机、Android 与 `--cloud`。

## 一句提示完成 Agent 配置

### 复制配置提示词

将以下提示词粘贴到 Claude Code、Codex、Cursor、Gemini CLI、OpenClaw、Hermes 或 Pi 中 (MIT 开源协议，无需账号，无需大模型 API Key)：

```text
请帮我安装 MIT 开源的 phone-cli (`npm install -g phone-cli`，或每条命令使用 `npx -y phone-cli`，无需账号也无需大模型 API Key)，执行 `phone skill install` 注册技能，运行 `phone doctor` 和 `phone devices`，并参考 https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/onboarding.md 和 https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/install.md 引导我连接 iPhone (iOS 27+ USB/Wi-Fi/Tailscale 或 WDA/模拟器)、Android (Wi-Fi、USB 或模拟器) 或本地 vphone-cli 3.x 设备。当多个 Agent 共用同一设备时，先使用 `phone claim <device> --ttl 120 --holder <agent>` 申请租约，操作完成后用 `phone release <device> --token <token>` 释放。
```

### 可直接粘贴的 `AGENTS.md` 片段

把下面这段简短说明加到项目的 `AGENTS.md` (或 `CLAUDE.md`) 中，让 Claude Code、Codex、Cursor 与 Pi 在各个会话里默认使用 `phone-cli`：

```markdown
## Mobile devices (phone-cli)

Use `phone` (`phone-cli`, MIT, zero account or model key) as the default tool for real iPhones (iOS 27+ USB, Wi-Fi, or Tailscale; older iOS and Xcode Simulators via `phone wda` or `--wda-url`), Android phones and emulators (Wi-Fi, USB, or Direct ADB), and local `vphone-cli` 3.x guests.

- Run `phone devices` to list ready targets (or `phone doctor` if none appear).
- When running parallel agents against a shared device, claim it first with `phone claim <device> --ttl 120 --holder <agent> --json`, pass `--lease <token>` on commands, and finish with `phone release <device> --token <token>`.
- Read screens with `phone snapshot -i` (or `phone read -i`), then act using generational refs (`phone tap eN --seq <n>`, `phone type "text" --ref eN --seq <n>`). Always take a fresh `phone snapshot -i` after a screen change or `stale_ref` error.
```

不带 `--agent` 或 `--dir`/`--target` 运行 `phone skill install` 时，命令会扫描你的用户主目录 (`--scope user`，默认) 或当前工作区 (`--scope project`) 下已存在的 Agent 根目录 (`.claude`、`.codex`、`.cursor`、`.gemini`、`.openclaw`、`.hermes`、`.pi/agent` 或 `.pi`、`.agents`)，一次性把完整的 4 个技能文件安装到所有检测到的目录并打印完整安装路径。若上述目录均不存在，则默认安装到 `.agents/skills/phone/SKILL.md`。你也可以通过 `--agent <name>` 指定单个 Agent，或用 `--dir <dir>` (别名 `--target <dir>`) 指定自定义目录。

```bash
phone skill show
phone skill install
phone skill install --agent claude --scope user
phone skill install --agent codex --scope user
phone skill install --agent cursor --scope project
phone skill install --agent gemini --scope user
phone skill install --agent openclaw --scope user
phone skill install --agent hermes --scope user
phone skill install --agent pi --scope user
phone skill install --dir ./custom-skills-dir
```

`phone skill install` 会将打包内置的 4 个文件 (`SKILL.md`、`onboarding.md`、`install.md`、`setup-prompt.md`) 一并安装。

### MCP 服务器配置

`phone mcp` 会在本地启动 stdio JSON-RPC 2.0 MCP 服务器；传入 `--cloud` 后即可对接 Lusor Cloud 云手机。如需多 Agent 并发访问，可运行 `phone mcp --http [127.0.0.1:8788]` (可附加 `--bearer-token-env <ENV_VAR>`) 启动仅限本地回环的 Streamable HTTP MCP 服务器 (`POST`/`GET`/`DELETE /mcp`)，内置 `Mcp-Session-Id` 按会话隔离与 `Host`/`Origin`/`Sec-Fetch-Site` DNS 重绑定防护。两种传输方式共暴露 16 个 MCP 工具名 (`tools/list` 列出 15 个工具，另保留向后兼容的 `phone_cdp` 别名)：

- **核心控制与浏览器 (13 个工具名)。** `phone_devices`、`phone_doctor`、`phone_snapshot`、`phone_read`、`phone_tap`、`phone_type`、`phone_swipe`、`phone_scroll`、`phone_press`、`phone_open`、`phone_screenshot`、`phone_browser` (保留 `phone_cdp` 别名)。`phone_snapshot` 与 `phone_read` 还支持 `read: "tree" | "hybrid"` 以及仅限本地的 `som: true` (返回内联 Set-of-Mark PNG 图像块)；设备工具均支持用于多 Agent 设备锁定的 `lease` 和 `waitSecs`，以及用于已配对 iOS 27+ Wi-Fi/Tailscale RemotePairing 的 `ios_host`。
- **只读内联应用地图 (3 个工具)。** `phone_map_show`、`phone_map_route`、`phone_map_validate`。出于安全考虑，这三个 `phone_map_*` MCP 工具仅接受内联 `map` JSON 对象并拒绝宿主机文件 `path` 参数；读取本地磁盘文件请使用本地 CLI `phone map`。

使用 `phone mcp add [all|claude|cursor|codex|pi] [--http [url]] [--bearer-token-env <ENV_VAR>]` (别名 `phone add-mcp`) 可离线输出各客户端配置，也可以一键或单行命令安装：

- **Cursor:** [一键安装到 Cursor](https://cursor.com/en/install-mcp?name=phone-cli&config=eyJjb21tYW5kIjoibnB4IiwiYXJncyI6WyIteSIsInBob25lLWNsaSIsIm1jcCJdfQ==)
- **VS Code:** [一键安装到 VS Code](https://insiders.vscode.dev/redirect/mcp/install?name=phone-cli&config=%7B%22type%22%3A%22stdio%22%2C%22command%22%3A%22npx%22%2C%22args%22%3A%5B%22-y%22%2C%22phone-cli%22%2C%22mcp%22%5D%7D)
- **Pi:** 运行 `pi install npm:pi-phone-cli` (零依赖原生 Pi 扩展，提供 21 个扁平 `phone_*` 工具、`/phone` 命令与内置 `SKILL.md`)
- **Claude Code 插件市场:** 运行 `/plugin install phone-cli --marketplace lusor-ai/phone-cli`

```bash
# 输出可直接粘贴的 MCP 客户端配置 (stdio 或 Streamable HTTP)
phone mcp add
phone mcp add claude --http http://127.0.0.1:8788/mcp

# 启动面向多 Agent 并发的本地回环 Streamable HTTP MCP 服务器
phone mcp --http 127.0.0.1:8788 --bearer-token-env PHONE_MCP_TOKEN

# Pi (原生扩展与技能)
pi install npm:pi-phone-cli

# Claude Code (单行安装 MCP)
claude mcp add phone-cli -- npx -y phone-cli mcp

# Codex (单行安装 MCP)
codex mcp add phone-cli -- npx -y phone-cli mcp
```

也可以将 stdio 服务器手动加入任意 MCP 客户端配置：

```json
{
  "mcpServers": {
    "phone": {
      "command": "npx",
      "args": ["-y", "phone-cli", "mcp"]
    }
  }
}
```

在服务器环境变量中配置 `LUSOR_API_KEY` 并将参数改为 `["-y", "phone-cli", "mcp", "--cloud"]`，即可用同一套 `phone_*` 工具控制你的 Lusor Cloud 工作区云手机。

## 安全上手与常用操作

绝大多数命令默认输出精简、节省 Token 的紧凑文本 (`phone read` 默认输出 Markdown)。传入 `--json` 可获得严格 JSON 输出，传入 `--format <compact|markdown|json>` (`markdown` 可简写为 `md`) 可自由切换格式。

先从只读检查命令开始，确认驱动就绪并查看当前屏幕内容：

```bash
phone doctor
phone devices
phone snapshot
```

在执行操作前，先阅读 `phone snapshot` 打印出的元素引用再挑选目标控件。下面示例中的 `e4` 与 `e2` 仅作示意；每次界面变化后，引用新元素前都应重新运行 `phone snapshot`：

```bash
# 1. 打开应用或 URL 并获取快照 (含 seq 与 e0..eN 引用)
phone open com.apple.Preferences
phone snapshot

# 2. 携带 --seq 校验点击快照中的引用
phone tap e4 --seq 1

# 3. 界面变化后重新获取快照，再对新页面元素输入文本
phone snapshot
phone type "Wi-Fi" --ref e2 --clear --submit

# 4. 滚动、滑动并返回主屏幕 (back 与 recent 为 Android 按键)
phone scroll down --amount 0.6
phone swipe up
phone press home

# 5. 保存截图或查看浏览器标签页
phone screenshot ./screen.png
phone browser tabs
```

### 代际引用与 `StaleRefError`

`phone snapshot` (别名 `phone tree`，传入 `-i` 仅输出可交互元素) 会为当前屏幕分配单调递增的 `seq` 序号和 `e0..eN` 元素引用。会话状态按设备自动保存在 `~/.phone-cli/sessions/` (可用 `--session` 或 `--id` 覆盖)。

在 `phone tap` 或 `phone type --ref` 中传入 `--seq <n>` 时，如果此前的操作或等待已推进了快照序号，命令会拒绝过期引用并返回最新屏幕内容，避免误点旧元素。你也可以按 0 起始索引的声明式选择器 (`--text`、`--desc` 或 `--res`，可选 `--index`) 或坐标 (`phone tap 540 1200`) 实时定位控件。

## 命令参考

### 全局参数

| 参数 | 说明 |
| --- | --- |
| `--device <id-or-name>`, `-d <id-or-name>` | 按设备 ID、自定义别名 (`phone devices rename`) 或显示名称指定设备。省略时自动选择唯一就绪的本地手机。 |
| `--platform <ios\|android\|macos>` | 将设备解析范围限定为 `ios` (同时接受 `iphone`)、`android` 或 `macos` (别名 `mac`、`desktop`，仅限本地原生 macOS 桌面控制)。 |
| `--direct-adb` | 使用内置无守护进程纯 Rust Direct ADB，通过 USB (`nusb`) 与无线 ADB TLS 1.3 (`STLS`) 连接，无需外部 `adb` 守护进程 (也可设置 `PHONE_CLI_DIRECT_ADB=1`)。 |
| `--embedded-usbmuxd` | 通过仅限当前用户的 Unix 套接字启用内置 `usbmuxd` USB 复用器 (也可设置 `PHONE_CLI_EMBEDDED_USBMUXD=1`；Linux 缺少 `/var/run/usbmuxd` 时自动启用，设为 `0` 可关闭)。 |
| `--ios-host <ip-or-host[:port]>` | 在无 `usbmuxd` 和无 Bonjour 的情况下，通过带认证的 RemotePairing 经 Wi-Fi 或 Tailscale 直连已配对的 iOS 27+ 设备 (也可设置 `PHONE_CLI_IOS_HOST`，默认端口 `49152`)。需先用 `phone devices pair-remote` 配对。 |
| `--wda-url <url>` | 通过隔离隧道、USB `iproxy` 或 iOS 模拟器连接到 Lusor 的 `apps/ios-wda` 运行器地址 (提供 `/state` 与 `/inputs/launch`，并非原版 Appium WebDriverAgent)，以替代原生 iOS 27+ 驱动。 |
| `--vphone-sock <path>` | 直接连接到本地 `vphone-cli` 3.x Unix 套接字 (`vphone.sock`，也可通过 `VPHONE_SOCK` 配置)。 |
| `--vphone-url <url>` | 连接到仅限本地回环的 `vphone-cli` 3.x HTTP RPC 端点 (`http://127.0.0.1:<port>`，可选 `VPHONE_API_TOKEN`，也可通过 `VPHONE_API_URL` 配置)。非本地回环 URL 会被拒绝。 |
| `--x86sim-bin <path>` | 覆盖 Linux 上严格进程外调用的可选外部 `x86sim` 二进制路径 (也可通过 `X86SIM_BIN` 配置，默认查找 `PATH` 中的 `x86sim`)。 |
| `--x86sim-url <url>` | 连接到仅限本地回环的 `x86sim` HTTP 控制端点 (`http://127.0.0.1:<port>`，可选 `X86SIM_TOKEN`，也可通过 `X86SIM_URL` 配置)。非本地回环 URL 会被拒绝。 |
| `--x86sim-sock <path>` | 连接到本地 `x86sim` Unix 控制套接字 (也可通过 `X86SIM_SOCK` 配置)。 |
| `--cloud` | 使用 `LUSOR_API_KEY` 在 Lusor Cloud 云手机上执行命令。 |
| `--daemon` | 将符合条件的本地命令路由至常驻热态本地守护进程 (也可设置 `PHONE_CLI_DAEMON=1`)。 |
| `--daemon-sock <path>` | 覆盖守护进程 Unix 套接字路径 (或 Windows TCP 描述符路径，也可设置 `PHONE_CLI_DAEMON_SOCK`)。 |
| `--humanize` | 对 `tap`、`type`、`swipe`、`scroll` 与 `swipe-catch` 启用拟人触控轨迹 (曲线缓入缓出滑动、限定在控件边界内的点击抖动与按压停留、自然打字节奏；也可设置 `PHONE_CLI_HUMANIZE=1`，默认关闭)。 |
| `--session <name>`, `--id <name>` | 覆盖 `~/.phone-cli/sessions/` 中默认的按设备会话名称。 |
| `--lease <token>` | 目标设备已被租用时，传入 `phone claim` 或 `phone lease acquire` 返回的有效设备租约令牌。 |
| `--wait-secs <0..3600>` | 设备已被租用时，最多等待 `N` 秒释放而不是立即报错退出。 |
| `--format <compact\|markdown\|json>` | 选择输出格式 (`compact`、`markdown`、`md` 或 `json`；`phone map show` 另支持 `mermaid`)。 |
| `--json` | 输出严格 JSON 而非紧凑文本。 |

### 命令列表

全部 28 个扁平 CLI 命令：

| 命令 | 用法 | 说明 |
| --- | --- | --- |
| `devices` | `phone devices [rename <id-or-name> <alias> \| rename <id-or-name> --clear \| unname <id-or-name> \| wifi [id-or-name] \| pair-remote <host[:port]> [--pin <6-digits> \| --pin-env <ENV_VAR>] [--udid <id>] [--usb] \| unpair-remote <id-or-host>]` | 列出已连接的本地 Apple 设备 (iPhone、iPad、保留 `simctl` `deviceTypeIdentifier` 的模拟器、`vphone-cli` 3.x 虚拟 iOS/iPadOS/tvOS/watchOS/visionOS 访客、已保存的 iOS 27+ RemotePairing 端点以及进程外 Linux `x86sim` 模拟器)、Android 设备 (手机、平板、Android TV、Fire TV、Wear OS)，或配合 `--cloud` 列出云端工作区设备，并在 compact、Markdown 与 JSON 输出中包含 `formFactor` 和 `deviceOs` 元数据；支持保存自定义别名 (`~/.phone-cli/devices.json`)、开启 iPhone Wi-Fi lockdown 访问，以及显式配对/取消配对 iOS 27+ RemotePairing Wi-Fi 或 Tailscale 主机 (`~/.phone-cli/ios-remote-pairings/`)。 |
| `doctor` | `phone doctor [ios\|android\|macos\|cloud]` | 检查 `ios`、`android`、`macos` 或 `cloud` 的驱动健康状况、传输就绪状态 (包括 Direct ADB、内置 `usbmuxd`、macOS 辅助功能与屏幕录制权限、本地视觉后端以及 macOS 上的 `phone wda start` 提示) 与凭据配置。 |
| `wda` | `phone wda setup [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--timeout-s <n>]` / `phone wda start [--port <n>] [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--foreground] [--timeout-s <n>]` / `phone wda stop [--port <n>] [--timeout-s <n>]` / `phone wda status [--port <n>]` | 面向 iOS 27 之前 iPhone (含进程内 `usbmuxd` 转发) 与已启动 iOS/iPhone 模拟器的 macOS Xcode WebDriverAgent 自动配置与生命周期管理。仅限本地 CLI 使用。 |
| `snapshot` | `phone snapshot [-i] [--read tree\|hybrid] [--som] [--som-out <path>] [--screenshot [path]] [--base64]` (别名 `phone tree`) | 读取当前 UI 无障碍树并标记 `seq` 与 `e0..eN` 元素引用。传入 `-i` 仅列出可交互元素，`--read hybrid` 融合零 API Key 本地视觉检测，`--som` (或 `--som-out <path>`) 生成 Set-of-Mark `e0..eN` PNG 叠加图 (未指定 `--read tree` 时自动隐含 `--read hybrid`，仅限本地)，`--screenshot` 在同一次调用中保存 PNG 截图。 |
| `read` | `phone read [-i] [--read tree\|hybrid] [--som] [--som-out <path>] [--screenshot [path]] [--base64]` | 默认以整洁的 Markdown 格式读取当前屏幕 (可用 `--format compact` 或 `--json` 覆盖)，支持可选 `--read hybrid`、`--som` 叠加图 (仅限本地) 与 `--screenshot` 截图。 |
| `tap` | `phone tap <ref> [--seq <n>]` / `phone tap <x> <y>` / `phone tap --text\|--desc\|--res <val> [--index <n>]` | 按快照引用 (可选 `seq` 校验)、精确坐标或实时 0 起始选择器执行点击。 |
| `type` | `phone type <text> [--ref <eN> [--seq <n>] \| --text\|--desc\|--res <val> [--index <n>]] [--clear] [--submit]` | 向当前聚焦输入框或指定目标控件输入 ASCII 或 Unicode 文本，支持可选 `seq` 校验、0 起始选择器 `--index`、清空与提交。 |
| `swipe` | `phone swipe <x1> <y1> <x2> <y2> [--ms <n>]` / `phone swipe <up\|down\|left\|right> [--ms <n>]` | 执行坐标滑动或方向滑动，支持自定义毫秒时长 (`--ms`，`1` 到 `60000`，默认 `300`) 及可选 `--humanize`。 |
| `swipe-catch` | `phone swipe-catch <up\|down\|left\|right\|x1 y1 x2 y2> [--ms <1..5000>] [--catch-after-ms <0..300>] [--catch-hold-ms <100..300>] [--catch-back-px <0..5000>]` | 在屏幕边界内执行带刹停的轻甩滑动手势以平稳止住惯性滚动 (仅限本地；Android 上使用设备端 Helper DEX `swipe_catch`，iOS 上使用原生抬手前驻停或 WDA catch，其他路径自动回退至宿主机实现；支持 `--humanize`)。 |
| `scroll` | `phone scroll <up\|down\|left\|right> [--amount <0.05..0.95>]` | 沿指定方向滚动屏幕比例距离 (推荐 `0.05` 到 `0.95`，可接受 `(0.0, 1.0]`，默认 `0.6`，支持可选 `--humanize`)。 |
| `press` | `phone press <key>` | 发送核心按键 (`home`、`back`、`enter`、`backspace`、`tab`、`escape`、`up`、`down`、`left`、`right`、`recent`、`search`、`volume-up`、`volume-down`、`power`)、TV 方向键与媒体遥控键 (`dpad_up`、`dpad_down`、`dpad_left`、`dpad_right`、`dpad_center`/`select`/`ok`、`menu`、`play_pause`、`media_play`、`media_pause`、`media_next`、`media_prev`、`rewind`、`fast_forward`、`channel_up`、`channel_down`、`mute`、`captions`、`guide`、`info`) 或 Wear OS / Watch 按键 (`stem_primary`/`crown`/`watch_button`、`stem_1`、`stem_2`、`stem_3`、`sleep`、`wakeup`)。 |
| `open` | `phone open <app-or-url>` | 按 Bundle ID、包名、应用别名或 URL 启动应用。 |
| `no-thanks` | `phone no-thanks [--direct]` | 通过设置或主屏幕长按从已连接的 iPhone 或 Android 手机卸载 Claude (`com.anthropic.claude`) 并验证删除结果 (传入 `--direct` 确认直接卸载)。 |
| `screenshot` | `phone screenshot [path] [--base64]` | 将 PNG 截图保存到指定路径或默认路径，或通过 `--base64` 输出 base64 编码的 PNG 数据。 |
| `browser` (`cdp`) | `phone browser <tabs\|ws\|url [new-url]\|eval <js>\|call <method> [params-json]> [--port <n>] [--tab <id-or-index>] [--protocol <webkit\|cdp>] [--cdp-compat]` | 在 Android Chrome/WebView 与 iOS 27+ WebKit Inspector 桥接上检查浏览器标签页、输出或提供 WebSocket 端点、执行 JavaScript、读取或跳转 URL、发送原始 JSON-RPC 调用。`--protocol <webkit\|cdp>` 与 `--cdp-compat` 仅适用于 `phone browser ws` (不可同时指定 `--protocol webkit` 与 `--cdp-compat`)。`--cloud` 模式下仅支持搭配 `--device <id>` 执行 `ws` (返回 Cloud Android CDP WebSocket URL)。 |
| `map` | `phone map <show\|route\|validate\|sanitize\|record> ...` | 对标准 `app-map.json` 文件执行渲染 (`--format compact\|markdown\|json\|mermaid`)、路径规划 (`--to`、`--app`、`--from-title`、`--max-depth`)、校验 (`--strict`)、PII 与原始坐标边清理 (`--out`、`--in-place`、`--drop-points`) 或录制 (`--out`、`--steps`、`--interval-ms`、`--sanitize`，仅限本地)。 |
| `walk` | `phone walk [--app <app>] [--max-steps <n>] [--max-depth <n>] [--out <path>] [--checkpoint <path>] [--resume <path>] [--sanitize] [--dry-run]` | 无需大模型 API Key，通过 BFS 与安全拦截列表以及原子检查点 (`0600`) 探索本地应用。仅限本地使用。 |
| `live` | `phone live [--port <0..65535>] [--interval-ms <100..10000>] [--read-only] [--open]` | 启动本地 `127.0.0.1` 浏览器 Live View，提供可交互元素叠加层、同时可视化浏览器与本地 CLI/MCP 操作的纯浏览器端点击波纹动画、方向滑动轨迹与顶部动作横幅 (设备截图保持干净无遮挡)、一键停止按钮、CSRF 防护控制及可复制的 `phone` 命令。仅限本地使用。 |
| `record` | `phone record [--out <dir>] [--max-steps <1..500>] [--interval-ms <200..10000>] [--duration-s <1..600>] [--video] [--audio [--audio-device <name>]] [--sanitize] [--script]` | 将带时间戳的 UI 步骤 (`0600` 权限 `steps.json`) 与 PNG 关键帧录制到私有 `0700` 目录，可选生成 `recording.mp4`、`audio.wav`、PII 脱敏以及 `0700` 权限 `replay.sh`。仅限本地 (拒绝 `--cloud`)。如果录制进程在中途被强制终止，请改用新的 `--out` 目录，或在确认无录制进程运行后移除 `.phone-record.lock`。 |
| `watch` | `phone watch <recording-dir-or-video> [--ocr auto\|tesseract\|byok\|none] [--transcribe auto\|whisper\|none] [--byok-url <url>] [--byok-model <name>] [--max-frames <1..500>] [--fps <0.1..10.0>] [--loop-threshold <2..20>] [--out <path>] [--format compact\|markdown\|json]` | 使用纯 Rust 离线分析 `phone record` 目录或独立视频文件中的画面切换、卡顿以及周期 2 到 4 的循环状态，可选开启本地 `tesseract` OCR、本地 Whisper 音频转写 (`PHONE_CLI_WHISPER_MODEL`) 或自备密钥的 BYOK 视觉 OCR (`https://` 或本地回环 `http://` `--byok-url` 配合 `--byok-model` 与 `PHONE_CLI_API_KEY` 或 `OPENAI_API_KEY`，其余情况零网络请求)。仅限本地 CLI 使用 (拒绝 `--cloud`)。 |
| `setup vision` (`vision`) | `phone setup vision [--model default\|ppocr-en\|ui-det\|all\|<id>] [--dir <path>] [--status] [--dry-run]` / `phone vision status [--dir <path>]` | 下载并按 `SHA-256` 校验可选的 `Apache-2.0` / `MIT` 本地 ONNX OCR 与 UI 检测模型到 `~/.cache/phone-cli/vision/` (`PHONE_CLI_VISION_DIR`)，或检查本地视觉后端就绪状态 (`apple-vision`、`onnx-runtime`、`tesseract`、`contrast-ui-box`)。 |
| `android pair` | `phone android pair <host:port> (<code> \| --code-env <ENV_VAR>)` | 无需外部 `adb` 二进制，直接使用纯 Rust 通过 TLS 1.3 + Ed25519 SPAKE2 完成 Android 无线调试配对 (同时支持读取 `PHONE_CLI_PAIRING_CODE`)。 |
| `skill` | `phone skill [show\|install] [--agent claude\|codex\|cursor\|gemini\|openclaw\|hermes\|pi] [--scope user\|project] [--target\|--dir <dir>]` | 打印或安装全部 4 个内置 `phone-cli` Agent 技能文件 (`SKILL.md`、`onboarding.md`、`install.md`、`setup-prompt.md`)。省略 `--agent` 与 `--target`/`--dir` 时自动探测已安装的本地 Agent 目录并全部安装 (若均未找到则回退至 `.agents/skills/phone/SKILL.md`)，随后输出全部安装路径。 |
| `claim` | `phone claim [device] [--ttl-secs <1..86400> \| --ttl <1..86400>] [--holder <label>] [--pid <pid>] [--wait-secs <0..3600>] [--force]` | 为指定设备或唯一就绪本地设备申请独占单驱动租约 (共用 `~/.phone-cli/leases.json`)。若其他 Agent 正在占用且未传入 `--force`，会返回 `device_leased` 错误并给出当前持有者、PID 与剩余 TTL。 |
| `release` | `phone release [device] [--token <token> \| --lease <token>] [--force]` | 通过 `--token` 或全局 `--lease` 释放活跃的本地设备租约，或显式传入 `<device>` 与 `--force` 强制释放。 |
| `lease` | `phone lease <acquire\|renew\|release\|status> [device] [--ttl-secs <1..86400>] [--holder <label>] [--pid <pid>] [--token <token>] [--force]` | 为多 Agent 协作申请、续期、释放或查看带单调隔离令牌与僵死 PID 回收的按设备独占 TTL 租约 (`~/.phone-cli/leases.json`)。 |
| `daemon` | `phone daemon <start [--idle-secs <0..86400>] [--foreground] \| stop \| status>` | 启动、停止或查看基于仅限当前用户 Unix 套接字 (Windows 下为带 Bearer Token 的本地回环 TCP) 的常驻热态本地守护进程，以加速连续 CLI 调用并复用 Android Helper DEX 通道。 |
| `mcp` | `phone mcp [--http [<addr> \| --bind <addr> \| --port <n>]] [--bearer-token-env <ENV_VAR>]` / `phone mcp add [all\|claude\|cursor\|codex\|pi] [--http [url]] [--bearer-token-env <ENV_VAR>]` | 在本地或 `--cloud` 模式下启动 stdio 或本地回环 Streamable HTTP JSON-RPC 2.0 MCP 服务器 (16 个工具名：`tools/list` 列出 15 个加 `phone_cdp` 别名；`--http` 下 `<addr>`、`--bind <addr>` 与 `--port <n>` 最多选传一个；经 HTTP 控制 macOS 桌面时必须提供 `--bearer-token-env`)，或离线输出客户端配置 (`phone add-mcp` / `--print-config`)。 |

## 需要无人值守或并发多台手机？

本地模式直接在你自己的 iPhone、Android 设备或模拟器上运行，无需账号也无需模型 Key。当你需要无人值守任务、干净重置或并发多台云手机时，可在 [app.lusor.ai](https://app.lusor.ai) 创建 `LUSOR_API_KEY`，并传入 `--cloud` 即可将控制命令与 `phone mcp` 指向托管的 Lusor Cloud iPhone 与 Cloud Android。在 `--cloud` 模式下，浏览器调试支持对 Cloud Android 执行 `phone --cloud --device <id> browser ws` (或 `cdp ws`)，`tabs`、`eval`、`url` 与 `call` 仅限本地模式；`map record`、`walk`、`live`、`record` 与 `watch` 仅限本地模式 (云手机请使用 Lusor 控制台内置的托管 Cloud Live View)。源码仓库位于 [github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli)，`phone-cli` 文档位于 [docs.phone-cli.dev](https://docs.phone-cli.dev)，Lusor Cloud 文档位于 [docs.lusor.ai](https://docs.lusor.ai)。

## 实用提示

- **预编译包与源码编译。** 预编译归档提供 macOS (`arm64`、`x64`) 与 Linux (`x64`) 版本。Windows 与 Linux (`arm64`) 请使用 Rust 从源码编译 (`git clone https://github.com/lusor-ai/phone-cli && cd phone-cli/crates && cargo build --release -p phone-cli`)。
- **iOS 27+ 与旧版 iOS 及模拟器。** 运行 iOS 27+ 的真实 iPhone 可通过 USB、Wi-Fi 或 Tailscale 直接控制，无需 Xcode 与 WebDriverAgent。iOS 27 之前的 iPhone (如 iOS 26) 与已启动的 iOS/iPhone 模拟器在安装了 Xcode 的 macOS 上可使用 `phone wda`，或通过 `--wda-url <url>` 连接 Lusor 的 `apps/ios-wda` 运行器 (提供 `/state` 与 `/inputs/launch`，并非原版 Appium WebDriverAgent)。在 macOS 上，`phone devices` 也会自动发现并分类已启动的 iPad、Apple TV、Apple Watch 与 Vision Pro 模拟器。
- **默认本地隐私保护。** 本地命令不需要 Lusor 账号，不需要大模型 API Key，也不发送任何遥测数据。仅当你显式传入 `--cloud` 与 `LUSOR_API_KEY` 时才会发起云端调用。

## 配套项目

- `pi-phone-cli` ([npm](https://www.npmjs.com/package/pi-phone-cli))。零依赖原生 Pi 扩展与技能，封装 `phone-cli` (`pi install npm:pi-phone-cli`)。
- [`blood-phone`](https://github.com/lusor-ai/blood-phone) ([npm](https://www.npmjs.com/package/blood-phone))。首个使用 Blood 编写的手机控制工具 (1.45 MiB 精简单一二进制，1.17 ms 冷启动，零外部依赖)。
- `device-cli` ([npm](https://www.npmjs.com/package/device-cli), [crates.io](https://crates.io/crates/device-cli))。基于 `phone-cli` 的多设备包装工具，覆盖手机、平板、电视、手表、模拟器、仿真器与本地 `vphone-cli` 3.x 访客。
- `tvos-cli` ([npm](https://www.npmjs.com/package/tvos-cli), [crates.io](https://crates.io/crates/tvos-cli))。面向 tvOS 与电视遥控工作流的 `phone-cli` Apple 平台默认包装工具。
- `watchos-cli` ([npm](https://www.npmjs.com/package/watchos-cli), [crates.io](https://crates.io/crates/watchos-cli))。面向 watchOS 工作流的 `phone-cli` Apple 平台默认包装工具。
- `wear-cli` ([npm](https://www.npmjs.com/package/wear-cli), [crates.io](https://crates.io/crates/wear-cli))。带 Android 平台默认值与 Wear OS 按键示例的 `phone-cli` 包装工具。

## 参与贡献

[github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli) 是 CLI、平台驱动、文档以及脱敏应用地图 (`app_maps/<app>/app-map.json`) 的 Pull Request 仓库。如需反馈可复现问题，请附带脱敏后的命令输出提交到 [github.com/lusor-ai/phone-cli/issues](https://github.com/lusor-ai/phone-cli/issues)，提 PR 前请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。应用地图 PR 需遵循 [app_maps/SCHEMA.md](app_maps/SCHEMA.md) 并通过 `phone map validate <path> --strict` 校验。

在应用技能目录迁移完成前，移动应用技能请按照 [CONTRIBUTING.md#app-skills](https://github.com/lusor-ai/lusor/blob/main/CONTRIBUTING.md#app-skills) 提交至 [github.com/lusor-ai/lusor](https://github.com/lusor-ai/lusor)。新技能与招聘挑战请提交至 `skills-unverified/<app>/SKILL.md`，已验证技能的更新请提交至 `skills/<app>/`。

## 致谢

`phone-cli` 基于以下开源项目与开放标准构建：

- Jackson Coxson 的 [`idevice`](https://github.com/jkcoxson/idevice) 与 [`jktcp`](https://github.com/jkcoxson/jktcp) (MIT 协议)。为免 Xcode 的 iOS 27+ 控制提供 CoreDevice 隧道、RSD、DDI/Cryptex1、HID 与 WebInspector 协议栈。
- Android Platform Tools (`adb` 与 `uiautomator`) 及 Chrome DevTools Protocol (CDP)。提供 Android 设备控制、UI 无障碍树与浏览器调试能力。
- [Appium WebDriverAgent](https://github.com/appium/WebDriverAgent) (BSD-3-Clause)。为旧版 iOS 与 iOS 模拟器上 `phone wda` 及 `--wda-url` 使用的 Lusor [`apps/ios-wda`](https://github.com/lusor-ai/lusor/tree/main/apps/ios-wda) 运行器提供上游基础。
- [Model Context Protocol (MCP)](https://modelcontextprotocol.io)。为 `phone mcp` 提供标准 stdio JSON-RPC 2.0 协议支持。

**为什么做这个项目。** 编程 Agent 已经能熟练操控终端和浏览器，但真实手机仍然受困于 Xcode 签名、脆弱的 OCR 循环和一次性脚本。`phone-cli` 将真机 iPhone、Android 设备、模拟器与可选云手机统一在同一个高速二进制、同一套无障碍树引用模型和同一个 stdio MCP 服务器之后。

## 赞助商

`phone-cli` 由以下伙伴赞助：

- [Lusor](https://lusor.ai)：面向移动端 AI Agent 的托管 Cloud iPhone 与 Cloud Android、代理、实时回放与云端规模化能力。
- [BrowseApps](https://browseapps.sh)：收录经验证移动应用技能与交互式应用地图的开放目录。
- [Illusory](https://illusory.io)：面向数据驱动业务的裸金属移动与住宅代理。
- [ReqRouter](https://reqrouter.com)：面向开发者的代理聚合路由 (OpenRouter for proxies)，提供住宅与移动代理。

手头有闲置的 iPhone、Android 手机或手机机架？欢迎申请加入 [Lusor Earn](https://lusor.ai/earn)，为 AI Agent 托管真实设备。
