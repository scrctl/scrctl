# Sunshine 协议回环测试主机

这里的单客户端模拟主机独立于 Scrctl。所有 TCP 和 UDP 监听都固定在 `127.0.0.1`，没有局域网发现、真实桌面、应用启动、系统输入或录制功能。每次启动生成新的临时 RSA 身份和主机标识。示例 PIN 只用于本地测试，请勿传入真实凭据。

## 先跑自测

需要 Python 3.11+、`cryptography` 和带 libx264 的 FFmpeg。以下命令在仓库根目录执行。如果本机缺少 Python 依赖，可在虚拟环境内安装 `cryptography`。

```sh
cd tools/sunshine-lab
python3 -B -m unittest -v test_lab
```

自测使用两个随机回环端口，验证错误 PIN 拒绝、正确 PIN 的双向签名、mTLS、应用列表、启动、拒绝复用密钥和恢复。另两项测试校验加密音频包，并把多包 H.264 测试图解密重组后交给 FFmpeg，核对边缘和中心像素。只运行媒体自测可用 `python3 -B -m unittest -v test_lab.MediaTest`，无需开放端口。

## 从 Scrctl 验证配对和应用状态

两个终端均从仓库根目录开始。先在第一个终端启动全新主机。

```sh
python3 -B tools/sunshine-lab/host.py --port 51389 --pin 1234
```

看到 `ready` 后，在第二个终端运行指定测试。

```sh
cargo test --manifest-path core/Cargo.toml -p gamestream-host sunshine_lab_pair_launch_resume -- --ignored
```

收到 `resume` 后可按 Ctrl+C 关闭主机。每次重新测试都要重启主机以清空模拟应用状态。省略 `--enet` 时不监听控制端口，适用于独立验证 HTTP、mTLS 和加密 RTSP。

## 启用 ENet 和合成音视频

控制接收器使用 [cgutman/enet](https://github.com/cgutman/enet/tree/dc2b340ad5014bdda041b331a118410569475e04) 的 MIT 版本。需要 POSIX、C 编译器和 CMake。下列编译步骤仅写入被 Git 忽略的 `build/`，不安装系统库。已有该版本的头文件和静态库时，仅需调整 `cc` 的两个路径。

```sh
cd tools/sunshine-lab
(
set -e
mkdir -p build/enet
curl --fail --location --output build/enet.tar.gz \
    https://codeload.github.com/cgutman/enet/tar.gz/dc2b340ad5014bdda041b331a118410569475e04
echo '17b1fef4fd1f0d391fc44a4b88bedcf029fb0278e0f98cb8223d13f5b6f31a85  build/enet.tar.gz' | shasum -a 256 --check
tar -xzf build/enet.tar.gz --strip-components=1 -C build/enet
cmake -S build/enet -B build/enet-lib -DCMAKE_BUILD_TYPE=Release
cmake --build build/enet-lib --parallel 4
cc -Wall -Wextra -Ibuild/enet/include enet_host.c build/enet-lib/libenet.a -o build/lab-enet
)
```

构建成功后，在同一目录启动主机。

```sh
python3 -B host.py --port 51589 --pin 1234 --enet build/lab-enet --events build/events.jsonl
```

看到 `ready` 后，在另一个终端从仓库根目录运行 FFI 回环测试。测试使用固定 PIN `1234`，首次离线运行前需要准备好 Cargo 依赖。

```sh
cd core
SCRCTL_SUNSHINE_LAB_PORT=51589 cargo test --offline --locked -p rfb-ffi --features mac-hp --test sunshine_loopback -- --ignored --nocapture
```

客户端连接 `127.0.0.1:51589`，配对后选择 `Test Pattern`（应用 ID 1）。推荐 1280×720、60 fps、H.264 SDR 和双声道。主机使用 HTTP 基准端口，HTTPS 为 −5、视频 +9、控制 +10、音频 +11、RTSP +21。加密 RTSP 每个请求一条 TCP 连接。媒体使用 SETUP 分配的 16 字符标识和 4 字节序号。

事件按 JSON Lines 输出，指定 `--events` 时另行追加到文件。观察以下阶段可以定位中断位置。

- `pair` 的第 1 至 4 阶段交换证书和 PIN 证明，第 5 阶段验证 mTLS。明文 `serverinfo` 始终报告未配对。
- `applist` 后接 `launch` 或 `resume`。每次进入媒体会话需使用新 RI 密钥。
- `rtsp` 依次报告 OPTIONS、DESCRIBE、audio、video、control、ANNOUNCE、PLAY。
- `control_connect` 应为 `valid=true`。开启 ENet 时，主机等到成功验证控制 v2 的 `0x0302` 和 `0x0307` 后才发送媒体。仅将首次出现的控制消息类型写入事件，丢弃输入载荷。
- `ping` 分别确认视频和音频端口。`video` 与 `audio` 统计发送帧数，接收和解码结果应在客户端另行断言。`control_disconnect` 停止发送，模拟应用保留供恢复。

## 弱网与断流回归

用全新主机执行以下两条命令，分别在仓库根目录的两个终端运行。先等主机输出 `ready` 再启动客户端。

```sh
python3 -B tools/sunshine-lab/host.py --port 51589 --pin 1234 --enet tools/sunshine-lab/build/lab-enet --stress
```

```sh
SCRCTL_SUNSHINE_LAB_STRESS=1 SCRCTL_SUNSHINE_LAB_PORT=51589 cargo test --manifest-path core/Cargo.toml --offline --locked -p rfb-ffi --features mac-hp --test sunshine_loopback -- --ignored --nocapture
```

主机在压力模式下最多发送 60 秒。每 20 个 Opus 数据包丢弃 1 个，保留纠错包。视频从第 7、27、47 秒开始各中断 2 秒，序列号和媒体时间戳持续推进。客户端检查至少 58 秒的媒体时间线，要求三次中断均触发输入暂停，期间仍收到音频，且在新关键帧到达后自动恢复输入。随后断开并恢复同一个应用。此测试仅在回环主机发送端模拟丢包，不修改系统网络配置。

## 覆盖边界

模拟主机只提供一款合成应用，要求 `rtspenc` 和加密标志 7。画面为每秒交替背景色、中心带白块的 H.264 IDR 帧，支持 64×64 到 1920×1080 的偶数尺寸、1–120 fps。视频只发数据包，不生成视频纠错冗余。音频为 5 ms 的 48 kHz 双声道 Opus 静音，4 个数据包附 2 个修复包。默认每路最多发送 30 秒，主进程继续等待恢复或 Ctrl+C。测试覆盖本地协议互操作，真实 Sunshine 的权限、编码器、画面变化、丢包恢复和网络表现需要单独验证。

协议字段参考 [Sunshine v2026.914.233613](https://github.com/LizardByte/Sunshine/tree/63d35f702ee9e362e43263742981836ec0710384) 的 GameStream 线协议。模拟主机运行时不链接 Sunshine、Moonlight 或 Scrctl 客户端代码。
