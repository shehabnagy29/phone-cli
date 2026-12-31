# phone-cli

에이전트가 어떤 폰이든 직접 제어할 수 있게 합니다.

![phone-cli: 터미널에서 실제 iPhone 또는 Android 폰을 제어하세요](.github/assets/phone-cli-hero.jpg)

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
  <a href="#빠른-시작">빠른 시작</a> · <a href="#플랫폼-지원">플랫폼 지원</a> · <a href="#1프롬프트-에이전트-설정">1프롬프트 설정</a> · <a href="#mcp-서버-설정">MCP (원클릭)</a> · <a href="#명령어">명령어</a>
</p>

<!-- Keep these links. Translations will automatically update with the README. -->
[Deutsch](https://zdoc.app/de/lusor-ai/phone-cli) | 
[English](README.md) | 
[Español](https://zdoc.app/es/lusor-ai/phone-cli) | 
[Français](https://zdoc.app/fr/lusor-ai/phone-cli) | 
[日本語](https://zdoc.app/ja/lusor-ai/phone-cli) | 
**한국어** | 
[Português](https://zdoc.app/pt/lusor-ai/phone-cli) | 
[Русский](https://zdoc.app/ru/lusor-ai/phone-cli) | 
[简体中文](README.zh-CN.md)

`phone-cli`는 코딩 에이전트가 실제 iPhone, Android 폰, 에뮬레이터, 시뮬레이터, 선택적 클라우드 폰을 제어할 수 있는 단일 CLI 도구이자 MCP 서버(stdio 및 루프백 Streamable HTTP)입니다. 로컬 모드는 Lusor 계정, 모델 API 키, 텔레메트리 없이 사용자의 머신에서 바로 실행됩니다.

## 빠른 시작

```bash
npm install -g phone-cli
phone devices
phone doctor
phone snapshot
```

전역 설치 없이 `npx -y phone-cli devices`로 바로 실행할 수도 있습니다. 전역 설치 시 `phone` 바이너리와 `phone-cli` 별칭이 함께 제공됩니다.

사전 빌드된 npm 및 GitHub Release 바이너리는 macOS(`arm64`, `x64`)와 Linux(`x64`)를 지원합니다. Windows와 Linux(`arm64`)는 Rust로 소스에서 빌드해야 합니다(`git clone https://github.com/lusor-ai/phone-cli && cd phone-cli/crates && cargo build --release -p phone-cli`).

## v0.7.5에 포함된 기능

[github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli)의 `phone-cli` `v0.7.5`는 28개의 플랫 CLI 명령어 전체, `--format <compact|markdown|json>`(별칭 `md`), 내장 스킬 파일 4개, MCP 도구 이름 16개(stdio 및 루프백 Streamable HTTP)를 제공합니다.

- **전용 `phone no-thanks` 명령어 (`v0.7.1`).** 연결된 로컬 iPhone 또는 Android 기기에서 설정 앱 정보 또는 iOS 홈 화면 길게 누르기를 통해 Claude(`com.anthropic.claude`)를 제거하고 삭제를 검증합니다(25개 이상 언어와 다중 페이지 SpringBoard 지원, 모호한 상태에서는 안전하게 거부; 직접 OS 제거는 `--direct` / `--confirm`으로 명시 확인).

- **영구 웜 로컬 데몬 및 상주 Android Helper DEX (`v0.7.0`).** `phone daemon start|stop|status`가 소유자 전용 Unix 소켓(Windows에서는 256비트 Bearer 토큰 루프백 TCP)에서 기기 세션을 유지하며 `--idle-secs`(기본 `300`, `0` 비활성화)와 `--daemon` / `--daemon-sock`을 지원합니다. Android에서는 MIT 상주 Helper DEX(`PHONE_CLI_ANDROID_DEX`, 기본 `--stdio` 파이프)가 Wi-Fi ADB, USB ADB, Android 에뮬레이터에서 읽기와 액션을 가속하고 미설치 시 일반 `adb`로 폴백합니다.
- **서버리스 무데몬 USB/Wi-Fi 전송 (`v0.7.0`).** 순수 Rust Direct ADB(`--direct-adb` / `PHONE_CLI_DIRECT_ADB=1`, `nusb` USB + Wireless ADB TLS 1.3 및 `phone android pair` TLS 1.3 + Ed25519 SPAKE2 페어링)와 내장 Linux `usbmuxd`(`--embedded-usbmuxd` / `PHONE_CLI_EMBEDDED_USBMUXD=1`, Linux에서 `/var/run/usbmuxd` 부재 시 자동 활성화)로 외부 `adb` / `usbmuxd` 데몬 없이 동작합니다.
- **멀티 에이전트 동시성: Streamable HTTP MCP 및 기기 단일 드라이버 리스.** `phone mcp --http [127.0.0.1:8788]`가 `Mcp-Session-Id` 세션 격리, DNS 리바인딩 가드, 선택적 `--bearer-token-env` 인증을 갖춘 루프백 전용 Streamable HTTP MCP 서버를 제공하며 `phone mcp add`(`phone add-mcp`)로 클라이언트 설정 스니펫을 출력합니다. 최상위 `phone claim` / `phone release`(`v0.7.2`)와 `phone lease acquire|renew|release|status`(`v0.7.0`)가 동일한 `~/.phone-cli/leases.json` 저장소와 `--lease` / `--wait-secs`로 기기별 배타적 TTL 리스와 죽은 PID 자동 회수를 제공합니다. 비대화형 파이프, CI, JSON, MCP 실행에서는 불필요한 대화형 알림을 출력하지 않습니다.
- **옵트인 무키 로컬 하이브리드 비전 및 Set-of-Mark (`v0.7.0`).** `phone setup vision`(`phone vision <setup|status>`)이 `Apache-2.0` / `MIT` ONNX 모델을 `SHA-256` 검증 후 `~/.cache/phone-cli/vision/`에 설치하며, `phone snapshot` / `phone read`의 `--read <tree|hybrid>`와 `--som` / `--som-out`(로컬 전용)이 macOS Apple Vision, 선택적 ONNX Runtime, 로컬 `tesseract`, 내장 대비 UI 박스 검출기를 네이티브 접근성 트리와 결합합니다.
- **아웃오브프로세스 Linux `x86sim` 시뮬레이터 드라이버 (`v0.7.0`).** `x86_64` Linux에서 사용자가 별도 설치한 `x86sim`(`--x86sim-bin`/`X86SIM_BIN`, 루프백 `--x86sim-url`/`X86SIM_URL`, `--x86sim-sock`/`X86SIM_SOCK`)을 통해 iOS, iPadOS, tvOS, watchOS, visionOS 시뮬레이터를 GPL 코드 링크 없이 아웃오브프로세스로 제어합니다.
- **Tier 3 네이티브 macOS 데스크톱 제어 (`v0.7.0`).** macOS에서 `--platform macos`(별칭 `mac`, `desktop` 또는 `-d macos`)를 지정하면 Apple의 `AXUIElement`, `CGEvent`, `/usr/sbin/screencapture` API로 로컬 Mac 데스크톱 앱을 동일한 세대별 `{ ref, seq }` 참조, `--som` 오버레이, 단축키 조합(예: `cmd+c`)으로 제어할 수 있습니다. macOS 손쉬운 사용 권한(스크린샷 및 `--som`은 화면 기록 권한 포함)이 필요하며 로컬 전용(`--cloud` 및 모바일 전송 플래그와 병행 불가)이고, 기본 폰 자동 선택을 가로채지 않으며 Streamable HTTP MCP에서는 Bearer 인증(`phone mcp --http --bearer-token-env <VAR>`)이 필수입니다.
- **멀티 디바이스 분류 (`v0.7.0`).** `xcrun simctl` `deviceTypeIdentifier`를 보존해 이름이 바뀐 Apple 시뮬레이터(iPhone, iPad, Apple TV, Apple Watch, Vision Pro)를 정확히 분류하며, Android TV, Fire TV, Wear OS, 로컬 `vphone-cli` 3.x 게스트를 함께 지원합니다.
- **Live View 오버레이, 멀티 에이전트 스킬, Mac WDA, 녹화 및 분석.** `phone live` 브라우저 전용 탭 링/스와이프 궤적/Stop 버튼, `phone skill install` 8개 에이전트 루트 자동 감지, `phone wda`, `phone devices rename` / `wifi`, `snapshot --screenshot`, `phone browser`(`phone cdp`), `phone map`, `phone walk`, `phone record`, `phone watch`를 포함합니다.

## 플랫폼 지원

`phone-cli`는 네이티브 iOS 27+ 접근성 트리 및 HID 입력, USB/Wi-Fi/에뮬레이터 기반 Android `adb` 제어, 세대별 `{ ref, seq }` 스냅샷 참조, 내장 에이전트 스킬 및 MCP, 선택적 `--cloud` 플래그를 하나의 CLI로 제공합니다.

| 대상 | 연결 방식 및 OS | 화면 읽기 및 입력 | 브라우저 검사 | 계정 및 비용 |
| --- | --- | --- | --- | --- |
| 실제 iPhone (iOS 27+) | 단일 `phone` 바이너리에 내장된 USB, Wi-Fi, Tailscale 연결(페어링된 USB iPhone에서 CLI Wi-Fi 자동 활성화 및 Linux에서 `/var/run/usbmuxd` 부재 시 내장 `usbmuxd` 자동 활성화 포함). 사전 빌드 바이너리는 macOS(`arm64`, `x64`)와 Linux(`x64`)로 제공되며 Windows와 Linux(`arm64`)는 Rust로 소스 빌드합니다. Xcode, WebDriverAgent, Apple Developer 서명, 별도 `phone-ios` 바이너리가 필요 없습니다. | Mac iPhone 미러링 창을 캡처하지 않고 iOS 접근성 트리를 직접 읽고 네이티브 HID 터치와 키보드 입력을 전송합니다(선택적 로컬 `--read hybrid` 및 `--som` 지원). | 선택적 `--cdp-compat` 브리지를 포함한 Safari 및 WebView WebKit Inspector. | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| 실제 iPhone (iOS 27 미만) 및 Xcode 시뮬레이터 | Xcode가 설치된 macOS에서 `phone wda start`(또는 `phone wda start --simulator`)가 iOS 27 미만 iPhone과 부팅된 iOS/iPhone 시뮬레이터용 Lusor `apps/ios-wda` 러너를 `iproxy` 없이 인프로세스(`usbmuxd`)로 자동 빌드, 실행, 포워딩합니다. `simctl` `deviceTypeIdentifier`를 보존해 이름이 바뀐 시뮬레이터도 정확히 분류합니다. `--wda-url <url>`은 기본 Appium WebDriverAgent가 아니라 `/state`와 `/inputs/launch`를 제공하는 Lusor `apps/ios-wda` 러너에 격리 터널, USB `iproxy`, 시뮬레이터로 연결합니다. | `{ ref, seq }` 참조로 iOS 접근성 트리를 읽고 탭, 입력, 스와이프, 스크롤, 통합 `snapshot --screenshot`, 선택적 로컬 `--read hybrid` / `--som`을 실행합니다. | 브라우저/CDP 검사는 네이티브 iOS 27+ 또는 Android를 사용하세요. | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| 로컬 `vphone-cli` 3.x 가상 Apple 기기 | Full SIP가 켜진 Apple Silicon Mac에서 Xcode 없이 `phone devices`가 `~/.vphone/machines/*/vphone.sock`(및 Launchpad 소켓)의 실행 중인 `vphone-cli` 3.x VM을 자동 탐색하거나, `--vphone-sock <path>` 또는 루프백 `--vphone-url http://127.0.0.1:<port>`(`VPHONE_API_TOKEN`)로 연결합니다. | 네이티브 iOS 접근성 트리(`ui.tree`)와 세대별 `{ ref, seq }` 참조, HID 터치, 유니코드 입력, 하드웨어 키, FrontBoard URL 열기, PNG 스크린샷을 지원합니다. | 브라우저/CDP 검사는 실제 iOS 27+ 또는 Android를 사용하세요. | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| Linux `x86sim` Apple 시뮬레이터 (선택적 외부 도구) | `x86_64` Linux에서 `x86sim`을 별도 설치한 경우 `X86SIM_BIN` 또는 `PATH`의 `x86sim`(`--x86sim-bin`, 루프백 `--x86sim-url`, `--x86sim-sock`)으로 iOS, iPadOS, tvOS, watchOS, visionOS 시뮬레이터를 자동 탐색하며 미설치 시 조용히 건너뜁니다. GPL 코드 링크 없이 아웃오브프로세스로만 호출합니다. | 세대별 `{ ref, seq }` 참조, 탭, 입력, 스와이프, 스크롤, TV 리모컨 및 워치 크라운 키, 앱/URL 열기, PNG 스크린샷을 지원합니다. | 브라우저/CDP 검사는 실제 iOS 27+ 또는 Android를 사용하세요. | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| 실제 Android 및 에뮬레이터 (폰, 태블릿, Android TV, Fire TV, Wear OS) | USB `adb`, Wi-Fi 무선 디버깅 또는 `adb connect`, Android 에뮬레이터, 또는 서버리스 순수 Rust Direct ADB(`--direct-adb` `nusb` USB + Wireless TLS 1.3 및 `phone android pair` SPAKE2). 선택적 MIT 상주 Helper DEX가 읽기와 액션을 가속합니다. `phone devices`와 `phone doctor`에서 `formFactor` 및 `deviceOs`(`android`, `android-tv`, `fire-tv`, `wear-os`)를 자동 감지합니다. | `{ ref, seq }` 참조(선택적 로컬 `--read hybrid` / `--som`), D-pad 탐색용 `[focused]` 상태 배지, TV 리모컨 및 Wear OS 키, ASCII/유니코드 입력으로 Android UI 접근성 트리를 읽고 조작합니다. | `phone browser call`을 포함한 Chrome 및 WebView CDP. | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| 네이티브 macOS 데스크톱 (`--platform macos`, Tier 3) | macOS에서 `--platform macos`(별칭 `mac`, `desktop`) 또는 `-d macos`로 명시적 로컬 제어(`--cloud` 및 모바일 전송 플래그와 병행 불가, Streamable HTTP MCP에서는 Bearer 인증 필수). macOS 손쉬운 사용 권한(스크린샷 및 `--som`은 화면 기록 권한 포함)이 필요합니다. | `AXUIElement` 접근성 트리(`{ ref, seq }` 참조), `CGEvent` 클릭/입력/스크롤/단축키 조합, `/usr/sbin/screencapture` 메인 디스플레이 PNG 스크린샷 및 `--som` 오버레이를 지원합니다. | 네이티브 접근성 트리 기반 데스크톱 제어(모바일 브라우저/CDP는 iOS 27+ 또는 Android 사용). | 로컬 무료, 계정 불필요, 모델 API 키 불필요, 텔레메트리 없음. |
| 선택적 `--cloud` | `LUSOR_API_KEY`를 사용해 호스팅된 Lusor Cloud iPhone 및 Cloud Android에서 동일한 플랫 제어 명령어를 실행합니다. | 실제 App Store 및 Play Store 앱을 대상으로 무인 실행, Linux 접근, 병렬 실행을 위해 동일한 제어 명령어, `{ ref, seq }` 참조, `phone mcp` 도구를 제공합니다. | `phone --cloud --device <id> browser ws`(또는 `cdp ws`)가 Cloud Android CDP WebSocket URL을 반환합니다(`tabs`, `eval`, `url`, `call`은 로컬 전용). | `--cloud`를 사용할 때만 선택적 Lusor Cloud 계정과 크레딧이 필요합니다. |

네이티브 iOS 27+ 접근성 트리와 HID 입력은 단일 `phone` 바이너리에 직접 내장되어 있어 Xcode, WebDriverAgent, 별도 `phone-ios` 바이너리가 필요 없습니다. `PHONE_IOS_DRIVER_BIN`은 선택적 오버라이드로 유지되며, `--wda-url <url>`은 이전 iOS 러너와 Xcode 시뮬레이터를 지원하고, 로컬 `vphone-cli` 3.x VM은 `vphone.sock`(또는 `--vphone-sock` / 루프백 `--vphone-url`)으로 자동 탐색됩니다. Carryseed는 OCR 기반 화면과 암호화된 App Store 앱 미지원을 특징으로 하는 별도의 로컬 Mac iOS 유저랜드 샌드박스입니다. `phone-cli`는 실제 iPhone, Xcode 시뮬레이터, 로컬 `vphone-cli` 3.x VM, Android, `--cloud` 전반을 네이티브 접근성 트리와 세대별 참조로 통합하는 단일 CLI 및 MCP입니다.

## 1프롬프트 에이전트 설정

### 설정 프롬프트 복사 (Copy setup prompt)

아래 프롬프트를 Claude Code, Codex, Cursor, Gemini CLI, OpenClaw, Hermes, Pi에 붙여 넣으세요(MIT, 계정 및 모델 API 키 불필요).

```text
Install MIT phone-cli (`npm install -g phone-cli`, or run each command with `npx -y phone-cli`, zero account or LLM API key required), register the skill (`phone skill install`), run `phone doctor` and `phone devices`, and walk me through connecting my iPhone (iOS 27+ over USB, Wi-Fi, or Tailscale, or WDA/Simulator), Android (Wi-Fi, USB, or Emulator), or local vphone-cli 3.x device using https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/onboarding.md and https://github.com/lusor-ai/phone-cli/blob/main/skills/phone/install.md. When multiple agents share a device, claim it first with `phone claim <device> --ttl 120 --holder <agent>` and release it afterward with `phone release <device> --token <token>`.
```

### 바로 붙여 넣는 `AGENTS.md` 스니펫

프로젝트의 `AGENTS.md`(또는 `CLAUDE.md`)에 아래 짧은 블록을 추가하면 Claude Code, Codex, Cursor, Pi가 매 세션에서 기본적으로 `phone-cli`를 사용합니다.

```markdown
## Mobile devices (phone-cli)

Use `phone` (`phone-cli`, MIT, zero account or model key) as the default tool for real iPhones (iOS 27+ USB, Wi-Fi, or Tailscale; older iOS and Xcode Simulators via `phone wda` or `--wda-url`), Android phones and emulators (Wi-Fi, USB, or Direct ADB), and local `vphone-cli` 3.x guests.

- Run `phone devices` to list ready targets (or `phone doctor` if none appear).
- When running parallel agents against a shared device, claim it first with `phone claim <device> --ttl 120 --holder <agent> --json`, pass `--lease <token>` on commands, and finish with `phone release <device> --token <token>`.
- Read screens with `phone snapshot -i` (or `phone read -i`), then act using generational refs (`phone tap eN --seq <n>`, `phone type "text" --ref eN --seq <n>`). Always take a fresh `phone snapshot -i` after a screen change or `stale_ref` error.
```

`--agent`나 `--dir`/`--target` 없이 `phone skill install`을 실행하면 홈 디렉터리(`--scope user`, 기본값) 또는 현재 워크스페이스(`--scope project`)에서 기존 에이전트 루트(`.claude`, `.codex`, `.cursor`, `.gemini`, `.openclaw`, `.hermes`, `.pi/agent` 또는 `.pi`, `.agents`)를 스캔해 감지된 모든 에이전트 디렉터리에 4개 스킬 파일을 한 번에 설치하고 설치 경로를 출력합니다. 해당 디렉터리가 아직 없으면 `.agents/skills/phone/SKILL.md`로 폴백합니다. `--agent <name>`으로 특정 에이전트만 지정하거나 `--dir <dir>`(별칭 `--target <dir>`)로 원하는 폴더를 지정할 수도 있습니다.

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

`phone skill install`은 번들된 4개 파일(`SKILL.md`, `onboarding.md`, `install.md`, `setup-prompt.md`)을 항상 함께 설치합니다.

### MCP 서버 설정

`phone mcp`는 로컬에서, 또는 `--cloud` 전달 시 Lusor Cloud 폰을 대상으로 stdio JSON-RPC 2.0 MCP 서버를 실행합니다. 멀티 에이전트 동시 실행이 필요하면 `phone mcp --http [127.0.0.1:8788]`(선택적 `--bearer-token-env <ENV_VAR>`)으로 `Mcp-Session-Id` 세션 격리와 DNS 리바인딩 가드를 갖춘 루프백 전용 Streamable HTTP MCP 서버(`POST`/`GET`/`DELETE /mcp`)를 실행할 수 있습니다. 두 전송 방식 모두 총 16개 MCP 도구 이름(`tools/list` 15개 + 하위 호환 `phone_cdp` 별칭)을 제공합니다.

- **핵심 제어 및 브라우저 (13개 도구 이름).** `phone_devices`, `phone_doctor`, `phone_snapshot`, `phone_read`, `phone_tap`, `phone_type`, `phone_swipe`, `phone_scroll`, `phone_press`, `phone_open`, `phone_screenshot`, `phone_browser`(별칭 `phone_cdp` 유지). `phone_snapshot`과 `phone_read`는 로컬에서 `read: "tree" | "hybrid"`와 `som: true`를 지원하며, 기기 도구는 `lease`와 `waitSecs`를 지원합니다.
- **읽기 전용 인라인 앱 맵 (3개 도구).** `phone_map_show`, `phone_map_route`, `phone_map_validate`. 세 `phone_map_*` MCP 도구는 안전을 위해 인라인 `map` JSON 객체만 허용하고 호스트 파일 `path` 인자는 거부합니다. 디스크 파일을 읽으려면 로컬 CLI `phone map`을 사용하세요.

`phone mcp add [all|claude|cursor|codex|pi] [--http [url]] [--bearer-token-env <ENV_VAR>]`(별칭 `phone add-mcp`)로 클라이언트 설정 스니펫을 출력하거나, 원클릭 또는 한 줄 명령어로 설치할 수 있습니다.

- **Cursor:** [Cursor에 설치](https://cursor.com/en/install-mcp?name=phone-cli&config=eyJjb21tYW5kIjoibnB4IiwiYXJncyI6WyIteSIsInBob25lLWNsaSIsIm1jcCJdfQ==)
- **VS Code:** [VS Code에 설치](https://insiders.vscode.dev/redirect/mcp/install?name=phone-cli&config=%7B%22type%22%3A%22stdio%22%2C%22command%22%3A%22npx%22%2C%22args%22%3A%5B%22-y%22%2C%22phone-cli%22%2C%22mcp%22%5D%7D)
- **Pi:** `pi install npm:pi-phone-cli` 실행 (21개 플랫 `phone_*` 도구, `/phone` 명령어, 내장 `SKILL.md` 포함)
- **Claude Code 마켓플레이스:** `/plugin install phone-cli --marketplace lusor-ai/phone-cli` 실행

```bash
# 클라이언트 설정 스니펫 출력 (stdio 또는 Streamable HTTP)
phone mcp add
phone mcp add claude --http http://127.0.0.1:8788/mcp

# 동시 에이전트용 루프백 Streamable HTTP MCP 서버 실행
phone mcp --http 127.0.0.1:8788 --bearer-token-env PHONE_MCP_TOKEN

# Pi (네이티브 확장 + 스킬)
pi install npm:pi-phone-cli

# Claude Code (한 줄 MCP 설치)
claude mcp add phone-cli -- npx -y phone-cli mcp

# Codex (한 줄 MCP 설치)
codex mcp add phone-cli -- npx -y phone-cli mcp
```

또는 모든 MCP 클라이언트 설정에 stdio 서버를 직접 추가할 수 있습니다.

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

서버 환경에 `LUSOR_API_KEY`를 설정하고 `["-y", "phone-cli", "mcp", "--cloud"]`를 전달하면 동일한 `phone_*` 도구로 Lusor Cloud 워크스페이스 폰을 제어할 수 있습니다.

## 안전한 첫 실행 및 동작

대부분의 명령어는 기본적으로 토큰 효율적인 간결한 텍스트를 출력합니다(`phone read`는 기본적으로 Markdown 출력). 엄격한 JSON 출력이 필요하면 `--json`을 추가하고, 형식을 직접 지정하려면 `--format <compact|markdown|json>`(`markdown` 별칭 `md`)을 사용하세요.

먼저 읽기 전용 확인 명령어로 드라이버 상태와 현재 화면을 점검하세요.

```bash
phone doctor
phone devices
phone snapshot
```

액션을 실행하기 전에 `phone snapshot`이 출력한 참조를 확인하고 원하는 컨트롤을 선택하세요. 아래의 `e4`, `e2`는 예시 참조이며, 화면이 바뀐 뒤에는 항상 새 `phone snapshot`을 실행한 뒤 새 요소를 참조해야 합니다.

```bash
# 1. 앱 또는 URL을 열고 스냅샷 캡처 (seq + e0..eN 참조)
phone open com.apple.Preferences
phone snapshot

# 2. --seq 가드와 함께 스냅샷 참조 탭
phone tap e4 --seq 1

# 3. 새 화면의 요소를 지정하기 전에 스냅샷 다시 캡처
phone snapshot
phone type "Wi-Fi" --ref e2 --clear --submit

# 4. 스크롤, 스와이프, 홈 화면 복귀 (back과 recent는 Android 키)
phone scroll down --amount 0.6
phone swipe up
phone press home

# 5. 스크린샷 저장 또는 브라우저 탭 검사
phone screenshot ./screen.png
phone browser tabs
```

### 세대별 참조와 `StaleRefError`

`phone snapshot`(별칭 `phone tree`, `-i`로 인터랙티브 요소만 필터링)은 현재 화면에 단조 증가하는 `seq` 번호와 `e0..eN` 요소 참조를 부여합니다. 세션 상태는 기기별로 `~/.phone-cli/sessions/`에 자동 저장됩니다(`--session` 또는 `--id`로 변경 가능).

`phone tap`이나 `phone type --ref`에 `--seq <n>`을 전달하면 이전 동작이나 대기 이후 스냅샷 시퀀스가 바뀐 경우 오래된 참조를 거부하고 잘못된 요소를 누르는 대신 최신 화면을 반환합니다. 0 기반 선언적 셀렉터(`--text`, `--desc`, `--res`와 선택적 `--index`) 또는 좌표(`phone tap 540 1200`)로 실시간 지정할 수도 있습니다.

## 명령어 레퍼런스

### 전역 플래그

| 플래그 | 설명 |
| --- | --- |
| `--device <id-or-name>`, `-d <id-or-name>` | 기기 ID, 사용자 정의 별칭(`phone devices rename`), 또는 표시 이름으로 특정 기기를 지정합니다. 생략하면 단독 준비 로컬 기기를 자동 선택합니다. |
| `--platform <ios\|android\|macos>` | 기기 선택 범위를 `ios`(`iphone`도 허용), `android`, 또는 `macos`(로컬 전용 네이티브 macOS 데스크톱 제어, 별칭 `mac`, `desktop`)로 제한합니다. |
| `--direct-adb` | 내장 서버리스 순수 Rust Direct ADB(`nusb` USB + Wireless ADB TLS 1.3, 환경 변수 `PHONE_CLI_DIRECT_ADB=1`)를 사용합니다. |
| `--embedded-usbmuxd` | 소유자 전용 소켓에서 내장 `usbmuxd` USB 먹서를 사용합니다(환경 변수 `PHONE_CLI_EMBEDDED_USBMUXD=1`, Linux에서 `/var/run/usbmuxd` 부재 시 자동 활성화). |
| `--wda-url <url>` | 네이티브 iOS 27+ 대신 `/state`와 `/inputs/launch`를 제공하는 Lusor `apps/ios-wda` 러너 URL(기본 Appium WebDriverAgent 아님)에 격리 터널, USB `iproxy`, iOS 시뮬레이터로 연결합니다. |
| `--vphone-sock <path>` | 로컬 `vphone-cli` 3.x Unix 소켓(`vphone.sock`, 환경 변수 `VPHONE_SOCK` 지원)에 직접 연결합니다. |
| `--vphone-url <url>` | 루프백 전용 `vphone-cli` 3.x HTTP RPC 엔드포인트(`http://127.0.0.1:<port>`, 선택적 `VPHONE_API_TOKEN`, 환경 변수 `VPHONE_API_URL` 지원)에 연결합니다. 비루프백 URL은 거부됩니다. |
| `--x86sim-bin <path>` | Linux에서 아웃오브프로세스로 호출하는 선택적 외부 `x86sim` 바이너리 경로를 지정합니다(환경 변수 `X86SIM_BIN`). |
| `--x86sim-url <url>` | 루프백 전용 `x86sim` HTTP 제어 엔드포인트(`X86SIM_URL`, 선택적 `X86SIM_TOKEN`)에 연결합니다. 비루프백 URL은 거부됩니다. |
| `--x86sim-sock <path>` | 로컬 `x86sim` Unix 제어 소켓(`X86SIM_SOCK`)에 연결합니다. |
| `--cloud` | `LUSOR_API_KEY`를 사용해 Lusor Cloud 폰에서 명령어를 실행합니다. |
| `--daemon` | 로컬 명령어를 영구 웜 로컬 데몬으로 라우팅합니다(환경 변수 `PHONE_CLI_DAEMON=1`). |
| `--daemon-sock <path>` | 데몬 Unix 소켓 경로를 재정의합니다(환경 변수 `PHONE_CLI_DAEMON_SOCK`). |
| `--humanize` | `tap`, `type`, `swipe`, `scroll`, `swipe-catch`에 자연스러운 터치 모션(곡선 이즈 인/아웃 스와이프, 요소 범위 내 탭 지터와 홀드, 자연스러운 타이핑 리듬)을 적용합니다(환경 변수 `PHONE_CLI_HUMANIZE=1`, 기본 꺼짐). |
| `--session <name>`, `--id <name>` | `~/.phone-cli/sessions/`에 저장되는 기본 기기별 세션 이름을 재정의합니다. |
| `--lease <token>` | `phone claim` 또는 `phone lease acquire`로 발급받은 활성 기기 리스 토큰을 전달합니다. |
| `--wait-secs <0..3600>` | 리스된 기기가 해제될 때까지 최대 `N`초 대기합니다. |
| `--format <compact\|markdown\|json>` | 출력 형식을 선택합니다(`compact`, `markdown`, `md`, `json`; `phone map show`는 `mermaid`도 지원). |
| `--json` | 간결한 텍스트 대신 엄격한 JSON을 출력합니다. |

### 명령어

28개의 플랫 CLI 명령어입니다.

| 명령어 | 사용법 | 설명 |
| --- | --- | --- |
| `devices` | `phone devices [rename <id-or-name> <alias> \| rename <id-or-name> --clear \| unname <id-or-name> \| wifi [id-or-name]]` | 연결된 로컬 Apple 기기(iPhone, iPad, `simctl` `deviceTypeIdentifier`를 보존하는 시뮬레이터, `vphone-cli` 3.x 가상 게스트, 아웃오브프로세스 Linux `x86sim` 시뮬레이터), Android 기기(폰, 태블릿, Android TV, Fire TV, Wear OS), 또는 `--cloud` 워크스페이스 기기를 나열하고 `formFactor`와 `deviceOs` 메타데이터를 표시합니다. 별칭 저장과 CLI iPhone Wi-Fi 활성화를 지원합니다. |
| `doctor` | `phone doctor [ios\|android\|macos\|cloud]` | `ios`, `android`, `macos`, `cloud`의 드라이버 상태, Direct ADB, 내장 `usbmuxd`, macOS 손쉬운 사용 및 화면 기록 권한, 로컬 비전 백엔드, macOS `phone wda start` 안내, 자격 증명을 점검합니다. |
| `wda` | `phone wda setup [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--timeout-s <n>]` / `phone wda start [--port <n>] [--simulator] [--team <id>] [--bundle-prefix <id>] [--wda-source <dir>] [--rebuild] [--foreground] [--timeout-s <n>]` / `phone wda stop [--port <n>] [--timeout-s <n>]` / `phone wda status [--port <n>]` | iOS 27 이전 iPhone(인프로세스 `usbmuxd` 포워딩 포함)과 부팅된 iOS/iPhone 시뮬레이터를 위한 macOS Xcode WebDriverAgent 자동 설정 및 수명 주기 관리자입니다. 로컬 전용, CLI 전용입니다. |
| `snapshot` | `phone snapshot [-i] [--read tree\|hybrid] [--som] [--som-out <path>] [--screenshot [path]] [--base64]` (별칭 `phone tree`) | 현재 UI 접근성 트리를 읽고 `seq`와 `e0..eN` 요소 참조를 부여합니다. `-i`로 인터랙티브 요소만 필터링하고 `--read hybrid`, `--som` Set-of-Mark 오버레이(로컬 전용), `--screenshot` 동시 캡처를 지원합니다. |
| `read` | `phone read [-i] [--read tree\|hybrid] [--som] [--som-out <path>] [--screenshot [path]] [--base64]` | 현재 화면을 기본적으로 깔끔한 Markdown으로 읽고(`--format compact` 또는 `--json`으로 변경 가능), `--read hybrid`, `--som`(로컬 전용), `--screenshot` 캡처를 지원합니다. |
| `tap` | `phone tap <ref> [--seq <n>]` / `phone tap <x> <y>` / `phone tap --text\|--desc\|--res <val> [--index <n>]` | 선택적 `seq` 가드가 있는 스냅샷 참조, 정확한 좌표, 또는 실시간 0 기반 셀렉터를 탭합니다. |
| `type` | `phone type <text> [--ref <eN> [--seq <n>] \| --text\|--desc\|--res <val> [--index <n>]] [--clear] [--submit]` | 포커스된 입력창이나 지정한 요소에 ASCII 또는 유니코드 텍스트를 입력합니다. 선택적 `seq` 가드, 0 기반 셀렉터 `--index`, 지우기, 제출을 지원합니다. |
| `swipe` | `phone swipe <x1> <y1> <x2> <y2> [--ms <n>]` / `phone swipe <up\|down\|left\|right> [--ms <n>]` | 좌표 스와이프 또는 방향 스와이프를 수행합니다. 지속 시간(`--ms`, `1`~`60000`, 기본값 `300`)과 `--humanize`를 선택할 수 있습니다. |
| `swipe-catch` | `phone swipe-catch <up\|down\|left\|right\|x1 y1 x2 y2> [--ms <1..5000>] [--catch-after-ms <0..300>] [--catch-hold-ms <100..300>] [--catch-back-px <0..5000>]` | 화면 경계 안에서 플릭 스와이프 후 관성을 멈추는 가드된 캐치 정지 제스처를 수행합니다(로컬 전용; Android Helper DEX `swipe_catch`, iOS 네이티브 정지 홀드 또는 WDA 캐치, 그 외 호스트 폴백 사용; `--humanize` 지원). |
| `scroll` | `phone scroll <up\|down\|left\|right> [--amount <0.05..0.95>]` | 지정 방향으로 화면 비율만큼 스크롤합니다(권장 `0.05`~`0.95`, 허용 `(0.0, 1.0]`, 기본값 `0.6`, `--humanize` 지원). |
| `press` | `phone press <key>` | 핵심 키(`home`, `back`, `enter`, `backspace`, `tab`, `escape`, `up`, `down`, `left`, `right`, `recent`, `search`, `volume-up`, `volume-down`, `power`), TV D-pad 및 미디어 리모컨 키(`dpad_up`, `dpad_down`, `dpad_left`, `dpad_right`, `dpad_center`/`select`/`ok`, `menu`, `play_pause`, `media_play`, `media_pause`, `media_next`, `media_prev`, `rewind`, `fast_forward`, `channel_up`, `channel_down`, `mute`, `captions`, `guide`, `info`), Wear OS / Watch 키(`stem_primary`/`crown`/`watch_button`, `stem_1`, `stem_2`, `stem_3`, `sleep`, `wakeup`)를 전송합니다. |
| `open` | `phone open <app-or-url>` | 번들 ID, 패키지 이름, 앱 별칭, 또는 URL로 앱을 실행합니다. |
| `no-thanks` | `phone no-thanks [--direct]` | 연결된 iPhone 또는 Android 폰에서 설정 또는 홈 화면 길게 누르기를 통해 Claude(`com.anthropic.claude`)를 제거하고 삭제를 검증합니다(직접 제거 확인은 `--direct`). |
| `screenshot` | `phone screenshot [path] [--base64]` | PNG 스크린샷을 지정 경로 또는 기본 경로에 저장하거나 `--base64`로 base64 인코딩된 PNG 데이터를 출력합니다. |
| `browser` (`cdp`) | `phone browser <tabs\|ws\|url [new-url]\|eval <js>\|call <method> [params-json]> [--port <n>] [--tab <id-or-index>] [--protocol <webkit\|cdp>] [--cdp-compat]` | Android Chrome/WebView와 iOS 27+ WebKit Inspector 브리지에서 브라우저 탭 검사, WebSocket 엔드포인트 출력/서빙, JavaScript 실행, URL 읽기/이동, raw JSON-RPC 호출을 수행합니다. `--protocol <webkit\|cdp>`와 `--cdp-compat`은 `phone browser ws` 전용입니다(`--protocol webkit`과 `--cdp-compat` 동시 사용 불가). `--cloud` 모드에서는 `--device <id>`와 함께 `ws`만 지원합니다(Cloud Android CDP WebSocket URL). |
| `map` | `phone map <show\|route\|validate\|sanitize\|record> ...` | 표준 `app-map.json` 파일을 렌더링(`--format compact\|markdown\|json\|mermaid`), 경로 탐색(`--to`, `--app`, `--from-title`, `--max-depth`), 검증(`--strict`), PII 및 raw 좌표 엣지 제거(`--out`, `--in-place`, `--drop-points`), 또는 녹화(`--out`, `--steps`, `--interval-ms`, `--sanitize`, 로컬 전용)합니다. |
| `walk` | `phone walk [--app <app>] [--max-steps <n>] [--max-depth <n>] [--out <path>] [--checkpoint <path>] [--resume <path>] [--sanitize] [--dry-run]` | LLM API 키 없이 안전 차단 목록과 원자적 체크포인트(`0600`)를 사용해 BFS로 로컬 앱을 탐색합니다. 로컬 전용입니다. |
| `live` | `phone live [--port <0..65535>] [--interval-ms <100..10000>] [--read-only] [--open]` | 인터랙티브 요소 오버레이, 브라우저 및 로컬 CLI/MCP 동작 모두에 대한 브라우저 전용 애니메이션 탭 링, 방향성 스와이프 궤적, 상단 액션 배너(스크린샷은 깨끗하게 유지), 원클릭 Stop 버튼, CSRF 보호 제어, 복사 가능한 `phone` 명령어를 제공하는 로컬 `127.0.0.1` 브라우저 Live View를 실행합니다. 로컬 전용입니다. |
| `record` | `phone record [--out <dir>] [--max-steps <1..500>] [--interval-ms <200..10000>] [--duration-s <1..600>] [--video] [--audio [--audio-device <name>]] [--sanitize] [--script]` | 타임스탬프가 포함된 UI 스텝(`0600` `steps.json`)과 PNG 키프레임을 비공개 `0700` 디렉터리에 녹화하며, 선택적으로 `recording.mp4`, `audio.wav`, PII 마스킹, `0700` `replay.sh`를 생성합니다. 로컬 전용(`--cloud` 거부)입니다. 녹화 프로세스가 도중에 강제 종료된 경우 새 `--out` 디렉터리를 사용하거나 실행 중인 녹화 프로세스가 없음을 확인한 뒤 `.phone-record.lock`을 삭제하세요. |
| `watch` | `phone watch <recording-dir-or-video> [--ocr auto\|tesseract\|byok\|none] [--transcribe auto\|whisper\|none] [--byok-url <url>] [--byok-model <name>] [--max-frames <1..500>] [--fps <0.1..10.0>] [--loop-threshold <2..20>] [--out <path>] [--format compact\|markdown\|json]` | `phone record` 디렉터리나 독립 동영상 파일을 오프라인에서 순수 Rust로 분석해 화면 전환, 멈춤, 주기 2~4 루프를 감지하며, 선택적으로 로컬 `tesseract` OCR, 로컬 Whisper 오디오 전사(`PHONE_CLI_WHISPER_MODEL`), 옵트인 BYOK 비전 OCR(`https://` 또는 루프백 `http://` `--byok-url` + `--byok-model` + `PHONE_CLI_API_KEY` 또는 `OPENAI_API_KEY`, 그 외 네트워크 호출 없음)을 실행합니다. 로컬 전용, CLI 전용(`--cloud` 거부)입니다. |
| `setup vision` (`vision`) | `phone setup vision [--model default\|ppocr-en\|ui-det\|all\|<id>] [--dir <path>] [--status] [--dry-run]` / `phone vision status [--dir <path>]` | 옵트인 `Apache-2.0` / `MIT` 로컬 ONNX OCR 및 UI 검출 모델을 `SHA-256` 검증 후 `~/.cache/phone-cli/vision/`에 설치하거나 로컬 비전 백엔드 준비 상태를 확인합니다. |
| `android pair` | `phone android pair <host:port> (<code> \| --code-env <ENV_VAR>)` | 외부 `adb` 바이너리 없이 순수 Rust로 Android 무선 디버깅을 TLS 1.3 + Ed25519 SPAKE2로 페어링합니다(`PHONE_CLI_PAIRING_CODE` 지원). |
| `skill` | `phone skill [show\|install] [--agent claude\|codex\|cursor\|gemini\|openclaw\|hermes\|pi] [--scope user\|project] [--target\|--dir <dir>]` | 번들된 `phone-cli` 에이전트 스킬 파일 4개(`SKILL.md`, `onboarding.md`, `install.md`, `setup-prompt.md`)를 출력하거나 설치합니다. `--agent`와 `--target`/`--dir`를 생략하면 설치된 로컬 에이전트 디렉터리를 자동 감지해 설치하고(없으면 `.agents/skills/phone/SKILL.md`로 폴백) 설치된 모든 경로를 출력합니다. |
| `claim` | `phone claim [device] [--ttl-secs <1..86400> \| --ttl <1..86400>] [--holder <label>] [--pid <pid>] [--wait-secs <0..3600>] [--force]` | 지정한 기기 또는 단독 준비 로컬 기기에 대한 배타적 단일 드라이버 리스를 획득합니다(`~/.phone-cli/leases.json` 공유). 다른 에이전트가 점유 중이고 `--force`가 없으면 현재 소유자, PID, 남은 TTL과 함께 `device_leased` 오류를 반환합니다. |
| `release` | `phone release [device] [--token <token> \| --lease <token>] [--force]` | `--token` 또는 전역 `--lease`로 활성 기기 리스를 해제하거나 명시적 `<device>`와 `--force`로 강제 해제합니다. |
| `lease` | `phone lease <acquire\|renew\|release\|status> [device] [--ttl-secs <1..86400>] [--holder <label>] [--pid <pid>] [--token <token>] [--force]` | 멀티 에이전트 동시 제어를 위해 단조 펜싱 토큰과 죽은 PID 회수를 지원하는 기기별 배타적 TTL 리스(`~/.phone-cli/leases.json`)를 획득, 갱신, 해제, 조회합니다. |
| `daemon` | `phone daemon <start [--idle-secs <0..86400>] [--foreground] \| stop \| status>` | 반복 CLI 호출과 상주 Android Helper DEX 채널을 유지하는 영구 웜 로컬 데몬을 시작, 중지, 조회합니다. |
| `mcp` | `phone mcp [--http [<addr> \| --bind <addr> \| --port <n>]] [--bearer-token-env <ENV_VAR>]` / `phone mcp add [all\|claude\|cursor\|codex\|pi] [--http [url]] [--bearer-token-env <ENV_VAR>]` | 로컬 또는 `--cloud`로 stdio 또는 루프백 Streamable HTTP JSON-RPC 2.0 MCP 서버를 시작하거나(16개 도구 이름: `tools/list` 15개 + `phone_cdp` 별칭, `--http`에서는 `<addr>`, `--bind <addr>`, `--port <n>` 중 하나만 선택, HTTP에서 macOS 데스크톱 제어 시 `--bearer-token-env` 필수) 클라이언트 설정 스니펫을 출력합니다(`phone add-mcp`). |

## 무인 실행이나 병렬 폰이 필요한가요?

로컬 모드는 계정이나 모델 키 없이 사용자의 iPhone, Android 기기, 에뮬레이터에서 실행됩니다. 무인 실행, 깨끗한 초기화, 병렬 폰이 필요하면 [app.lusor.ai](https://app.lusor.ai)에서 `LUSOR_API_KEY`를 발급받고 `--cloud`를 전달해 Lusor Cloud iPhone과 Cloud Android에서 동일한 제어 명령어와 `phone mcp`를 실행할 수 있습니다. `--cloud` 모드에서 브라우저 검사는 Cloud Android용 `phone --cloud --device <id> browser ws`(또는 `cdp ws`)를 지원하며 `tabs`, `eval`, `url`, `call`은 로컬 전용입니다. `map record`, `walk`, `live`, `record`, `watch`는 로컬 전용입니다(Cloud Phone에서는 Lusor 대시보드의 호스팅 Cloud Live View를 사용하세요). 소스는 [github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli), `phone-cli` 문서는 [docs.phone-cli.dev](https://docs.phone-cli.dev), Lusor Cloud 문서는 [docs.lusor.ai](https://docs.lusor.ai)에서 확인할 수 있습니다.

## 알아두면 좋은 점

- **사전 빌드 바이너리와 소스 빌드.** 사전 빌드된 아카이브는 macOS(`arm64`, `x64`)와 Linux(`x64`)로 제공됩니다. Windows와 Linux(`arm64`)에서는 Rust로 소스에서 빌드해야 합니다(`git clone https://github.com/lusor-ai/phone-cli && cd phone-cli/crates && cargo build --release -p phone-cli`).
- **iOS 27+와 이전 iOS 및 시뮬레이터.** iOS 27+ 실제 iPhone은 Xcode나 WebDriverAgent 없이 USB, Wi-Fi, Tailscale로 로컬에서 바로 동작합니다. iOS 27 이전 iPhone(예: iOS 26)과 부팅된 iOS/iPhone 시뮬레이터는 macOS + Xcode의 `phone wda` 또는 기본 Appium WebDriverAgent가 아닌 Lusor `apps/ios-wda` 러너(`/state`, `/inputs/launch` 제공)의 `--wda-url <url>`을 사용합니다. macOS에서 `phone devices`는 부팅된 iPad, Apple TV, Apple Watch, Vision Pro 시뮬레이터도 탐색하고 분류합니다.
- **기본 로컬 프라이버시.** 로컬 명령어는 Lusor 계정과 모델 API 키가 필요 없으며 텔레메트리를 전송하지 않습니다. 클라우드 호출은 `LUSOR_API_KEY`와 함께 `--cloud`를 명시적으로 전달할 때만 실행됩니다.

## 함께 쓰는 패키지

- [`blood-phone`](https://github.com/lusor-ai/blood-phone) ([npm](https://www.npmjs.com/package/blood-phone)). Blood로 만든 최초의 폰 제어 도구(1.45 MiB 스트립 단일 바이너리, 1.17 ms 콜드 스타트업, 외부 의존성 제로)입니다.
- `device-cli` ([npm](https://www.npmjs.com/package/device-cli), [crates.io](https://crates.io/crates/device-cli)). 폰, 태블릿, TV, 워치, 시뮬레이터, 에뮬레이터, 로컬 `vphone-cli` 3.x 게스트 전반을 다루는 `phone-cli` 멀티 디바이스 래퍼입니다.
- `tvos-cli` ([npm](https://www.npmjs.com/package/tvos-cli), [crates.io](https://crates.io/crates/tvos-cli)). tvOS 및 TV 리모컨 워크플로를 위한 Apple 플랫폼 기본값 `phone-cli` 래퍼입니다.
- `watchos-cli` ([npm](https://www.npmjs.com/package/watchos-cli), [crates.io](https://crates.io/crates/watchos-cli)). watchOS 워크플로를 위한 Apple 플랫폼 기본값 `phone-cli` 래퍼입니다.
- `wear-cli` ([npm](https://www.npmjs.com/package/wear-cli), [crates.io](https://crates.io/crates/wear-cli)). Android 플랫폼 기본값과 Wear OS 키 예제를 제공하는 `phone-cli` 래퍼입니다.

## 기여하기

[github.com/lusor-ai/phone-cli](https://github.com/lusor-ai/phone-cli)는 CLI, 플랫폼 드라이버, 문서, 정제된 앱 맵(`app_maps/<app>/app-map.json`)의 풀 리퀘스트 홈입니다. 재현 가능한 이슈는 민감 정보를 제거한 명령어 출력과 함께 [github.com/lusor-ai/phone-cli/issues](https://github.com/lusor-ai/phone-cli/issues)에 제보해 주세요. 풀 리퀘스트를 열기 전에 [CONTRIBUTING.md](CONTRIBUTING.md)를 읽어 주세요. 앱 맵 풀 리퀘스트는 [app_maps/SCHEMA.md](app_maps/SCHEMA.md)를 따르며 `phone map validate <path> --strict`를 통과해야 합니다.

앱 스킬 카탈로그 전환이 완료되기 전까지 모바일 앱 스킬은 [CONTRIBUTING.md#app-skills](https://github.com/lusor-ai/lusor/blob/main/CONTRIBUTING.md#app-skills)에 따라 [github.com/lusor-ai/lusor](https://github.com/lusor-ai/lusor)에 제출합니다. 새 스킬과 채용 챌린지는 `skills-unverified/<app>/SKILL.md`에, 검증된 업데이트는 `skills/<app>/`에 제출하세요.

## 크레딧

`phone-cli`는 다음 오픈소스 프로젝트와 표준을 기반으로 구축되었습니다.

- Jackson Coxson의 [`idevice`](https://github.com/jkcoxson/idevice) 및 [`jktcp`](https://github.com/jkcoxson/jktcp) (MIT 라이선스). Xcode 없는 iOS 27+ 제어를 구동하는 CoreDevice 터널, RSD, DDI/Cryptex1, HID, WebInspector 프로토콜 스택.
- Android Platform Tools(`adb` 및 `uiautomator`)와 Chrome DevTools Protocol(CDP). Android 기기 제어, UI 접근성 트리, 브라우저 검사.
- [Appium WebDriverAgent](https://github.com/appium/WebDriverAgent) (BSD-3-Clause). 이전 iOS 버전 및 iOS 시뮬레이터에서 `phone wda`와 `--wda-url`이 사용하는 Lusor [`apps/ios-wda`](https://github.com/lusor-ai/lusor/tree/main/apps/ios-wda) 러너의 업스트림 기반.
- [Model Context Protocol (MCP)](https://modelcontextprotocol.io). `phone mcp`가 제공하는 stdio JSON-RPC 2.0 서버.

**만든 이유.** 코딩 에이전트는 이미 터미널과 브라우저를 능숙하게 다루지만, 실제 폰은 여전히 Xcode 서명, 불안정한 OCR 루프, 일회성 스크립트 뒤에 가로막혀 있습니다. `phone-cli`는 실제 iPhone, Android 기기, 시뮬레이터, 선택적 클라우드 폰을 하나의 빠른 바이너리, 하나의 접근성 트리 참조 모델, 하나의 stdio MCP 서버 뒤에 통합합니다.
