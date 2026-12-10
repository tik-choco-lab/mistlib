<div align="center">

# mistlib

**面向浏览器与原生应用的 P2P 通信基础库**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · [日本語](README.ja.md) · 简体中文

</div>

## 快速试用

请从与你要构建的内容相符的一行开始。所有方式都使用同一个引擎，因此只要固定相同的版本和发现设置，浏览器、Unity 和原生节点就能加入同一个房间。

最短路径是“阅读 → 试用 → 集成”：先读文章《[如何制作 P2P 多人浏览器游戏](https://tik-choco.com/zh/p2p-multiplayer-game/)》，再用在线的[五分钟教程](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)（英文、日文）和[游戏演示](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/)试用，然后进入[安装](#安装)。

| 你想要 | 从这里开始 |
| --- | --- |
| 无需安装，让两个节点互发消息 | 在线的[五分钟教程](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)（英文、日文）：在另一个标签页或另一台设备上打开房间链接并发送消息。之后可以试试最多 4 人的[共享棋盘游戏演示](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/) |
| 在浏览器中制作小型多人游戏原型 | [多人游戏指南](https://tik-choco-lab.github.io/mistlib-examples/examples/web/p2p-multiplayer.html)（英文）和下面的 [P2P 多人游戏](#p2p-多人游戏)示例 |
| 在 Web 应用中使用 MistLib | 通过 npm 或固定版本的 CDN 地址[安装](#安装) |
| 使用 Unity | 要与浏览器收发消息，请使用 [mistlib-examples 的 Unity 封装](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser)（`MistEngine`，引擎 0.8.0-beta.6）。仅在 Unity 之间通信时，可使用实验性的 [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity#readme) 包（`MistClient`，引擎 0.7.1）。两者加载的引擎不同，不支持互相通信，请参阅 [Unity 包](COMPATIBILITY.md#unity-packages) |
| 使用 Python、C/C++ 或其他引擎 | [Releases](https://github.com/tik-choco-lab/mistlib/releases/latest) 中的原生库，以及 [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme) 中的封装和示例 |
| 查看使用 MistLib 的成品应用 | [使用 mistlib 的应用](#使用-mistlib-的应用) |

使用 AI 编程代理？让它读取 [llms.txt](llms.txt)，或安装[面向代理的 Skills](skills/README.md)。其中说明了如何固定版本、Unity 的两条路径，以及如何确认第一次消息交换。

以前使用 [MistNet](https://github.com/tik-choco-lab/mistnet)？MistNet 是较早的仅支持 Unity 的库。MistLib 是之后推出的库，同时支持浏览器和原生应用，新项目请使用 MistLib。

MistLib 是一个 Rust 库，用于构建支持消息传递、共享存储和媒体的 P2P 应用。它为浏览器提供 WebAssembly，为游戏引擎和桌面应用提供原生库。节点通过 Nostr 中继发现彼此，无需运维专用的信令服务器。

## 特性

|  |  |
| --- | --- |
| **传输** | 浏览器使用 WebRTC，原生节点之间还可以协商使用 ICE+QUIC |
| **消息传递** | 支持点对点发送和广播，可选择可靠或不可靠投递 |
| **多房间** | 单个进程可加入多个独立房间 |
| **共享存储** | 在节点之间复制内容寻址的数据块，并在浏览器中通过源私有文件系统（OPFS）持久化 |
| **媒体** | 通过 WebRTC 发送音频和视频轨道 |
| **可扩展的 3D 覆盖网络** | 兴趣区域（AOI）优先选择附近节点。通过连接数上限（默认每个节点 30 个，可配置）与覆盖网络转发支持大规模共享空间 |

## 使用场景

### P2P 多人游戏

MistLib 适用于无需专用游戏服务器的小规模对战或合作游戏。玩家加入同一个房间，与其他节点交换状态。用 `Delivery.UnreliableOrdered` 发送可由下一次更新替代的位置快照，用 `Delivery.Reliable` 发送准备就绪等需要按顺序送达的事件。

- 大规模对战中，如果所有玩家都需要高频接收彼此的状态，带宽和连接数可能成为瓶颈。兴趣区域（AOI）可以优先处理附近的节点。请按目标玩家人数和更新频率验证容量。
- 需要服务器权威模拟或强力反作弊的竞技游戏不适合纯 P2P 架构。游戏需要自行实现模拟、状态校验和权威判定。
- 此示例依赖双方均可访问的 Nostr 中继发现对方。默认的 STUN 有助于建立直连。受限的 NAT 或防火墙可能需要配置可达的 TURN 中继。参见 [排查对等节点无法直连的问题](#排查对等节点无法直连的问题)。

将以下代码保存为 `index.html`，按[单文件示例](#单文件示例)的方法提供页面。在两个标签页中输入不同的玩家 ID 和同一个新邀请码。用左右方向键改变位置，另一个标签页会显示更新。公开游戏演示见 [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme)。

```html
<!doctype html>
<meta charset="utf-8">
<pre id="players"></pre>
<script type="module">
import init, {
  init_with_config, join_room_async, register_event_callback,
  send_message_in_room, Delivery, MistEvent,
} from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js";

const id = prompt("Your player ID")?.trim();
const inviteCode = prompt("Shared invite code")?.trim();
if (!id || !inviteCode) throw new Error("Player ID and invite code are required.");

const room = "game";
const players = new Map();
const encoder = new TextEncoder();
const decoder = new TextDecoder();
let x = 0;

await init();
if (!init_with_config(id, JSON.stringify({
  signaling: { mode: "nostr", nostr: { inviteSalt: "mistlib-game-example", inviteCode } },
}))) throw new Error("Invalid MistLib configuration.");

register_event_callback((event, fromId, payload, roomId) => {
  if (roomId !== room) return;
  if (event === MistEvent.PeerDisconnected) players.delete(fromId);
  if (event !== MistEvent.Raw) return;
  const remoteX = Number(decoder.decode(payload));
  if (Number.isFinite(remoteX)) players.set(fromId, remoteX);
});

await join_room_async(room);
addEventListener("keydown", ({ key }) => {
  if (key === "ArrowLeft") x -= 1;
  if (key === "ArrowRight") x += 1;
});
setInterval(() => {
  send_message_in_room(room, "", encoder.encode(String(x)), Delivery.UnreliableOrdered);
  document.querySelector("#players").textContent = JSON.stringify([[id, x], ...players]);
}, 100);
</script>
```

## 单文件示例

<a id="五分钟教程"></a>
在线的[五分钟教程](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)只需要浏览器。本节把同样的内容做成一个 HTML 文件，供你自行保存和提供服务，以便阅读或修改代码。它使用不同的邀请盐值和房间（`lobby`），因此不会与在线教程或演示相互连接。

1. 在每台设备上把下面的代码保存到独立目录中的 `index.html`。在该目录中运行 `python3 -m http.server 8000 --bind 127.0.0.1`，然后用现代浏览器打开 `http://localhost:8000`。也可以先用同一台设备上的两个标签页试用。
2. 一台输入 `alice`，另一台输入 `bob`。为本次测试新选一个共享邀请码，并在两台设备上输入相同的值。双方都会加入 `lobby` 并使用默认的 Nostr 中继列表。
3. 在两个页面上查看连接和收到的消息。例如 Alice 的页面会显示 `Received from bob: hello`。

页面通过 CDN 加载测试版。两台设备都需要联网访问 CDN 和共同的 Nostr 中继。如果一直显示 `Joining lobby…`，请检查能否访问中继列表和中继。如果双方都已加入但仍在等待，请检查邀请码，并尝试使用同一个网络。遇到网络限制时请参阅 [排查对等节点无法直连的问题](#排查对等节点无法直连的问题)。

```html
<!doctype html>
<meta charset="utf-8">
<title>MistLib quickstart</title>
<pre id="log"></pre>
<script type="module">
const output = document.querySelector("#log");
const log = (message) => { output.textContent += message + "\n"; };
const encoder = new TextEncoder();
const decoder = new TextDecoder();

try {
  const nodeId = prompt("Peer ID (alice or bob)")?.trim();
  const inviteCode = prompt("Shared invite code")?.trim();
  if (!nodeId || !inviteCode) throw new Error("Enter a peer ID and invite code.");

  const {
    default: init, init_with_config, join_room_async, send_message_in_room,
    register_event_callback, MistEvent, Delivery,
  } = await import("https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js");
  await init();
  const ready = init_with_config(nodeId, JSON.stringify({
    signaling: { mode: "nostr", nostr: { inviteSalt: "mistlib-quickstart", inviteCode } },
  }));
  if (!ready) throw new Error("Invalid MistLib configuration.");

  const room = "lobby";
  register_event_callback((event, fromId, payload, roomId) => {
    if (roomId !== room) return;
    if (event === MistEvent.PeerConnected) {
      log(`Connected to ${fromId}. Sending hello…`);
      try {
        send_message_in_room(room, fromId, encoder.encode("hello"), Delivery.Reliable);
      } catch (error) {
        log(`Send failed: ${error}`);
      }
    } else if (event === MistEvent.Raw) {
      log(`Received from ${fromId}: ${decoder.decode(payload)}`);
    }
  });

  log(`Joining ${room}…`);
  await join_room_async(room);
  log(`Joined ${room}. Waiting for a peer…`);
} catch (error) {
  log(`MistLib error: ${error}`);
}
</script>
```

## 安装

请根据需要连接的节点选择版本。同一房间中的所有节点必须使用相同版本。

| 渠道 | 版本 | 适用场景 |
| --- | --- | --- |
| `beta` | `0.8.0-beta.6` | 建议从这里开始。需要与在线教程、游戏演示，或 mistlib-examples 的 Web、Python、Unity 封装通信时使用。配套的 Web 封装为 `@tik-choco/mistlib-web@0.3.1-beta.7` |
| `latest` | `0.7.3` | 所有节点都是你自己的应用，并且希望使用稳定渠道。它无法与教程或演示连接 |

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.6
# 稳定渠道，无法与教程或演示连接
npm install --save-exact @tik-choco/mistlib@0.7.3
```

在浏览器模块中通过 CDN 导入与教程相同的版本。

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js";
```

面向游戏引擎和桌面应用，请从
[Releases](https://github.com/tik-choco-lab/mistlib/releases/latest) 下载原生构建。

| 平台 | 文件 | 库 |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` —— 同一份 wasm 构建，供随项目分发 |

> [!IMPORTANT]
> 请务必固定版本。覆盖网络的 wire 协议可能在版本之间发生变化，同一次部署中的所有节点
> 必须运行相同版本。

已发布的 npm、Release、Unity 和示例中哪些版本可以互相通信，以及 Unity Editor Play Mode 的限制，请参阅
[COMPATIBILITY.md](COMPATIBILITY.md)（英文）。

Unity、Python 和 JavaScript 的封装以及可运行的示例位于
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples)。

### 已验证的范围

我们在一台 Linux 电脑内（回环网络、本地 Nostr 中继、不使用 STUN 或 TURN）确认：已发布的 0.8.0-beta.6 版本中，
浏览器节点和原生节点在每次试验中都完成了连接和消息收发。本仓库对浏览器与原生的 4 种组合各试验 10 次，
mistlib-examples 使用已发布的 Web 封装对每种组合各试验 100 次。在所有已发布版本中，以相同的节点 ID
重新加入或重启后，最初的消息会延迟约 8 秒，因此每次加入请使用新的节点 ID。修复已在 `develop` 中，尚未发布。

尚未评估：两台设备、真实网络与 NAT、公共中继、TURN、Unity Editor、Windows、macOS，以及 Chromium
以外的浏览器。详细信息和重新运行的方法请参阅 [CONNECTIVITY.md](CONNECTIVITY.md) 和
[COMPATIBILITY.md](COMPATIBILITY.md)（英文）。

## API

| 调用 | 作用 |
| --- | --- |
| `init_with_config(id, json)` | 创建节点。配置无效时返回 `false` |
| `join_room_async(id)` / `leave_room(id)` (Wasm), `join_room(ptr,len)` / `leave_room_id(ptr,len)` (native) | 加入或离开指定房间 |
| `leave_all_rooms()` | 离开所有房间 |
| `update_position(x, y, z)` | 上报自身位置 |
| `send_message(target, bytes, delivery)` | 发送给某个节点，或以 `""` 广播至整个房间 |
| `get_neighbors()` / `get_all_nodes()` | 以 JSON 获取当前房间的视图 |
| `storage_add(name, bytes)` / `storage_get(cid)` | 内容寻址存储 |
| `register_event_callback(fn)` | 节点、兴趣区域与房间事件 |
| `get_version()` / `get_build_info()` | 获取发布版本及实际加载的构建信息 |

WASM 的 `leave_room_id(id)` 是已弃用的别名；无参数的 `leave_room()` 仍离开所有房间，并仅警告一次。native 保留已弃用的 `void leave_room(void)`（所有房间）和 `void leave_room_id(const uint8_t*, size_t)` 符号。

`get_build_info()` 返回包含 `version`、`commit`、`dirty`、`profile` 和 `target` 的 JSON 字符串。
即使发布版本相同，也可以确认其对应的源代码提交以及是否包含本地修改。

不指定房间的版本会作用于你加入的所有房间：`send_message("", …)` 会向全部房间广播，
`get_neighbors()` 会合并所有房间的视图。使用多个房间的应用请改用带房间 ID 的
`*_in_room` 变体。

原生库通过 C ABI 提供接口，字符串以 `(指针, 长度)` 的形式传递。邻居和节点列表通过事件送达。
可指定房间的函数请参阅[原生 API](mistlib-native/src/ffi.rs)。

原生版 `get_version` / `get_build_info` 写入调用方提供的缓冲区；缓冲区不足时不复制，
而是返回所需字节数，因此可先以长度0调用来查询大小。

**投递模式** —— `Delivery.Reliable`（`0`）必达且保持顺序；`Delivery.UnreliableOrdered`
（`1`）可能丢失但绝不乱序；`Delivery.Unreliable`（`2`）可能丢失或乱序，延迟最低。
`Delivery.ReliableUnordered`（`3`）保证可靠投递，不保证顺序；可选通道不可用时回退到可靠有序通道。
事件 ID 同样可以从 `MistEvent` 取得。

## 配置

传给 `init_with_config`（或之后调用 `set_config`）的 JSON 对象。未指定的项保持默认值，
`get_config()` 会输出当前生效的配置，想确认有哪些键、各自是什么值，看它最快。

| 键 | 默认值 | 含义 |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` 优先使用本地中继；`"nostr"` 连接所有中继；`"websocket"` 使用 WebSocket 信令 |
| `signaling.nostr.relays` | *(空)* | 用于节点发现的中继。留空时会在启动阶段联网获取中继列表，若想自行掌控请显式指定 |
| `signaling.nostr.inviteSalt` / `inviteCode` | 占位值 | 将发现范围限定到你的应用的共享密钥 |
| `aoiRange` | `10.0` | 视为「附近」的半径（世界单位） |
| `maxConnectionCount` | `30` | 同时连接数的上限 |
| `hopCount` | `2` | 消息中继的最大跳数 |
| `maxMessageBytes` | `65536` | 单条消息的拒收阈值 |
| `storageMaxCapacityMb` | `8192` | 内容寻址存储的本地容量预算 |
| `iceServers` | 3 个公共 STUN | WebRTC 的 ICE 服务器。需要 TURN 时替换此项 |

### 排查对等节点无法直连的问题

默认的 `iceServers` 包含三个公共 STUN 服务器，不包含 TURN 服务器。STUN 帮助对等节点建立直连。移动网络、运营商级 NAT（CGNAT）或防火墙导致无法直连时，TURN 服务器可以中继流量。

1. 确认两个节点使用相同的邀请码加入了同一房间。让同一对节点换个网络重试。如果换网后能连接，但使用手机热点或企业网络时一直等待，请尝试 TURN。
2. 在两个节点上，将示例中的 `iceServers` 数组加入传给 `init_with_config` 的 JSON。该数组会替换默认列表，因此请保留仍需使用的 STUN 服务器。将 TURN URL、`username` 和 `credential` 替换为两个节点都能访问的 TURN 服务器所提供的值。如果 UDP 被封锁，且服务器支持 TCP，浏览器节点可以使用 `turn:turn.example.com:3478?transport=tcp` 这样的 TURN 端点。原生节点目前需要通过 UDP 访问 TURN 服务器。
3. 重启两个节点并重新加入房间，确认一个节点发送的消息能被另一个节点收到。

```json
{
  "iceServers": [
    { "urls": ["stun:stun.l.google.com:19302"] },
    { "urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "pass" }
  ]
}
```

## 从源码构建

工具链版本固定在 `rust-toolchain.toml` 中，`rustup` 会自动读取。

```sh
cargo build --release -p mistlib-native                        # .so / .dll / .dylib
cd mistlib-wasm && wasm-pack build --target web --release      # pkg/
```

## 使用 mistlib 的应用

一系列浏览器应用通过 mistlib 以点对点方式共享状态 —— [TC Space](https://tik-choco.github.io/tc-vrsns2/)、[TC Town](https://tik-choco.github.io/tc-town/)、[TC Chat](https://tik-choco.github.io/tc-chat/)、[TC Storage](https://tik-choco.github.io/tc-storage/) 等。可从 [TC Home](https://tik-choco.github.io/tc-home/) 浏览全部。

## 状态

仍在积极开发中，API 尚未稳定。每次发布都会打标签，但 wire 协议可能在版本之间发生变化。

## 许可

[Mozilla Public License 2.0](LICENSE)
