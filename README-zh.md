<p align="center"><a href="README.md">English</a> · <b>简体中文</b></p>

# OpenXPlay Relay

[OpenXPlay](https://github.com/OpenXPlay/OpenXPlay) 的中继：它作为 CarPlay 接收端连接 iPhone，再通过 [OpenXPlay-Stream](https://github.com/OpenXPlay/OpenXPlay-Stream) 的输出把会话转给车机，例如车机浏览器，或使用 MyLink 或 MyLife 连接。车机无需安装任何软件。

中继可在两种平台上运行：

- **Android 应用。** 运行在手机上，使用 [OpenXPlay-DiPlay](https://github.com/OpenXPlay/OpenXPlay-DiPlay) 作为 CarPlay 接收端，并使用 Kotlin 版 Stream 输出。
- **Linux 中继。** 运行在小型 Linux 设备上，例如 UFI003 USB 随身 Wi-Fi。CarPlay 接收端用 Rust 编写，Rust 版 Stream 输出作为独立的 `oxp-relay` 进程运行。设备支持文件位于 [OpenXPlay-Hardware](https://github.com/OpenXPlay/OpenXPlay-Hardware)。

两种平台都在 6975 端口提供同一个网页管理页面，用于 Wi-Fi 设置、iPhone 配对、输出配置和 MyLink 配对。

## 下载

- **Android 应用：**[openxplay-relay.apk](https://github.com/OpenXPlay/OpenXPlay-Relay/releases/latest/download/openxplay-relay.apk)（最新版本）
- **Linux 中继**（aarch64 设备）及所有版本：[Releases](https://github.com/OpenXPlay/OpenXPlay-Relay/releases)

设置方法见 [openxplay.org/zh/quick-start](https://openxplay.org/zh/quick-start)。

## 目录结构

| 目录 | 语言 | 内容 |
| --- | --- | --- |
| [`android/`](android) | Kotlin（Gradle） | Android 应用（`app/`）及其构建逻辑（`buildSrc/`） |
| [`rust/`](rust) | Rust（Cargo） | Linux 中继：`direlay-linux`（`openxplay-relay` 可执行文件）、`carplay-iap2` 和 `carplay-airplay`（CarPlay 协议 crate）、`vendor/`（打过补丁的依赖）、`packaging/`（systemd unit 和安装程序）、`scripts/` |
| [`admin-web/`](admin-web) | TypeScript（Vite） | 两种平台共用的管理页面 |

## 构建与测试

Android 构建以 Gradle 复合构建（composite build）的方式引入 DiPlay 和 Stream。默认要求二者检出在本仓库旁边（`../OpenXPlay-DiPlay`、`../OpenXPlay-Stream`）；如需使用其他位置，请传入 `-Pdiplay.dir=PATH` 或 `-Pstream.dir=PATH`（指向 Stream 的 `kotlin/` 目录）。

| 部分 | 要求 | 命令 |
| --- | --- | --- |
| 管理页面 | Node.js 20.19+ 或 22.12+ | `cd admin-web && npm ci && npm test && npm run build` |
| Android 应用 | JDK 17、Android SDK；需先构建管理页面和 Stream 的 `kotlin/web-receiver/dist` | `cd android && ./gradlew testDebugUnitTest assembleDebug` |
| Linux 中继 | Rust 稳定版 | `cd rust && cargo test` |
| 面向 aarch64 的 Linux 中继 | `rustup target add aarch64-unknown-linux-musl`、`llvm-tools`、clang | `rust/scripts/build-aarch64.sh` |

所有构建都使用 `stream.lock` 和 `diplay.lock` 中记录的 Stream 与 DiPlay 提交；本地检出不是该提交或有未提交改动时，Android 构建会给出警告（加 `-Prelay.strictSources=true` 则直接报错）。要升级锁定的提交，请先把新提交推送到该仓库的 `main`，再运行 `scripts/sources.sh bump stream`（或 `diplay`）并提交锁文件。

## AirPlay 屏幕镜像（Linux，可选）

Linux 中继还可以通过 AirPlay 屏幕镜像显示 iPhone 的屏幕，用于 CarPlay 不提供的应用。在“设置 › 输出”中打开 **AirPlay 屏幕镜像**（`airPlayMirror`，默认关闭；iPhone 列表中显示的名称为 `airPlayMirrorName`，默认 `OpenXPlay`）。iPhone 镜像期间，镜像画面和声音会在车机上替代 CarPlay；CarPlay 在后台继续运行，停止镜像后恢复显示。车机屏幕上的触摸不会控制 iPhone。

- **要求：**`PATH` 上有 1.73 或更高版本的 [UxPlay](https://github.com/FDH2/UxPlay)（命令名 `uxplay`），以及它进行 H.264 RTP 打包、`udpsink`、`audioconvert` 和 `audioresample` 所需的 GStreamer 插件（多数发行版为 gst-plugins-base、-good 和 -bad），并用 Avahi 发布 mDNS。缺少 `uxplay` 时，管理页面中的开关不可用。
- **支持范围：**屏幕镜像：H.264 画面直接转发、不重新编码，声音由 UxPlay 解码为 PCM 后转发。不支持 AirPlay 视频链接投送（例如视频应用里的 AirPlay 按钮）。
- iOS 有时只建立纯音频的 AirPlay 会话，这时车机仍显示 CarPlay。请在控制中心重新选择“屏幕镜像”。
- UxPlay 默认监听 TCP 和 UDP 端口 7300–7302（可在 `settings.json` 中用 `airPlayMirrorPort` 修改）；画面和声音只经本机回环 UDP 送到中继。

UxPlay 是以 GPL-3.0 授权的独立程序；中继以外部进程方式启动它，既不链接也不随附分发它。

## 参与贡献

贡献须遵循 [OpenXPlay 贡献者许可协议](https://github.com/OpenXPlay/OpenXPlay/blob/main/CLA.md)（协议文本为英文）。在任意一个 OpenXPlay 仓库的 pull request 里按提示回复一次即可，之后所有仓库的 CLA 检查都会通过。

## 许可证

本项目采用 [GNU Affero General Public License v3.0 (AGPLv3)](./LICENSE) 授权，仅限第 3 版。

本项目贡献的内容适用依据 AGPLv3 第 7 条设定的附加条款。修改版本必须在相应的法律声明中，以及用户界面中任何显著的“关于”、法律、页脚或署名位置，保留署名声明 `Powered by OpenXPlay.`，并附上指向原项目的可见链接：<https://github.com/OpenXPlay/OpenXPlay-Relay>。详见 [NOTICE](./NOTICE)。

CarPlay 协议 crate `rust/carplay-iap2` 和 `rust/carplay-airplay`，以及 `rust/direlay-linux/src/network/` 中的少量文件，派生自 DiPlay 和 xcertplay。它们仍采用 [GNU General Public License v3.0](./LICENSE-GPL-3.0)，仅限第 3 版；GPLv3 第 13 条允许将它们与本 AGPLv3 项目组合。构建产物还包含 OpenXPlay-Stream（AGPLv3），因此中继会向所有通过网络使用它的人提供源代码，包括通过车机浏览器使用的人。

如果贵组织的政策不允许使用 AGPLv3 许可的软件，或你希望免于履行 AGPLv3 的开源义务，请联系：[support@openxplay.org](mailto:support@openxplay.org)。豁免范围为 OpenXPlay 拥有的代码；派生自 DiPlay 和 xcertplay 的部分仍受 GPLv3 约束。

本仓库及其构建产物不包含任何 Apple 配件（MFi）身份凭据；要正常使用，需由用户自行提供。

MyLink 和 MyLife 是 OpenXPlay 自己的连接方式，只有一部分功能恰好能和部分车机自带的 CarLink、CarLife 互联功能配合使用，属于部分兼容，并非完整支持，效果也远不如安卓手机上的原生支持。OpenXPlay 是独立项目，与这些功能的厂商和组织没有任何关联，也未获得其认可或认证。CarLink、CarLife 等名称归各自权利人所有。

商标声明：Apple、iPhone、CarPlay、AirPlay、Siri、TestFlight、Apple Music、Bonjour、Mac、Safari 和 Xcode 是 Apple Inc. 在美国及其他国家和地区注册的商标。App Store 是 Apple Inc. 的注册服务商标。iOS 是 Cisco 的商标或注册商标。Android 和 Google 是 Google LLC 的商标。CarLink、CarLife、特斯拉（Tesla）、DLNA、Bluetooth、Wi-Fi、微信、微信支付、Telegram、网易云音乐、高德地图、蔚来、零跑、本田、荣威、小鹏、名爵、长城汽车、吉利、马自达、极氪，以及文中提到的其他汽车品牌、车型名称、App 名称和第三方标识，均为其各自权利人的商标或注册商标。OpenXPlay 是独立项目，与上述公司和组织没有任何关联，也未获得其认可、赞助或认证；文中提及这些名称仅用于说明兼容性。
