<div align="center">

# mistlib

**面向浏览器与原生应用的 P2P 通信基础库**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · [日本語](README.ja.md) · 简体中文

</div>

MistLib 是一个 Rust 库，用于构建支持消息传递、共享存储和媒体的 P2P 应用。它为浏览器提供 WebAssembly，为游戏引擎和桌面应用提供原生库。节点通过 Nostr 中继发现彼此，无需运维专用的信令服务器。

本文适用于 **mistlib v0.8.0-beta.10**。

## 快速试用

请从与你要构建的内容相符的一行开始。

| 你想要 | 从这里开始 |
| --- | --- |
| 无需安装，立即试用 | [在线五分钟教程](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)：打开后选择 **Room link**，在另一个标签页或设备中打开并互发消息 |
| 用自己的 HTML 文件实现同样的流程 | [五分钟教程](#五分钟教程)：保存一个 HTML 文件，在本地提供页面，并在两个浏览器标签页中打开。无需构建或注册账号 |
| 在网页或 Web 应用中加入 P2P | 从 CDN 或 npm 加载 WebAssembly 包。参见[安装](#安装)和[用法](#用法) |
| 制作小型 P2P 游戏原型 | 先和朋友试玩在线的[共享棋盘游戏](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/)，再以 [P2P 多人游戏](#p2p-多人游戏)为起点 |
| 使用 Unity、Python 或 JavaScript 封装 | [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples/blob/main/README.zh-CN.md)：封装、可运行的演示，以及连接 Unity 与浏览器的步骤。应使用哪个 Unity 软件包，请参阅 [Unity](#unity) |
| 在 C、C++ 或其他引擎中嵌入原生库 | 在[安装](#安装)中下载原生构建，并调用[原生 C ABI](#原生-c-abi) |
| 查看基于 MistLib 的应用 | [使用 mistlib 的应用](#使用-mistlib-的应用) |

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

关于 P2P 游戏如何连接玩家、适用场景以及与服务器架构相比的取舍，参见 tik-choco.com 上的文章[什么是 P2P 游戏？](https://tik-choco.com/zh/p2p-multiplayer-game/)。

- 大规模对战中，如果所有玩家都需要高频接收彼此的状态，带宽和连接数可能成为瓶颈。兴趣区域（AOI）可以优先处理附近的节点。请按目标玩家人数和更新频率验证容量。
- 需要服务器权威模拟或强力反作弊的竞技游戏不适合纯 P2P 架构。游戏需要自行实现模拟、状态校验和权威判定。
- 此示例依赖双方均可访问的 Nostr 中继发现对方。默认的 STUN 有助于建立直连。受限的 NAT 或防火墙可能需要配置可达的 TURN 中继。参见 [排查对等节点无法直连的问题](#排查对等节点无法直连的问题)。

将以下代码保存为 `index.html`，按[五分钟教程](#五分钟教程)的方法提供页面。在两个标签页中输入不同的玩家 ID 和同一个新邀请码。用左右方向键改变位置，另一个标签页会显示更新。在线演示见 [MistLib 演示列表](https://tik-choco-lab.github.io/mistlib-examples/examples/web/demos.zh-CN.html)。

```html
<!doctype html>
<meta charset="utf-8">
<pre id="players"></pre>
<script type="module">
import init, {
  init_with_config, join_room_async, register_event_callback,
  send_message_in_room, Delivery, MistEvent,
} from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js";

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

## 五分钟教程

如果想在写代码之前先试用，请打开[在线教程](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)。以下步骤是自己制作同类页面的方法。在线教程和演示目前仍加载引擎 0.8.0-beta.6，因此无法与按这些步骤制作的页面连接。哪些版本可以互相连接，请参阅 [COMPATIBILITY.md](COMPATIBILITY.md)（英文）。

1. 在每台设备上把下面的代码保存到独立目录中的 `index.html`。在该目录中运行 `python3 -m http.server 8000 --bind 127.0.0.1`，然后用现代浏览器打开 `http://localhost:8000`。也可以先用同一台设备上的两个标签页试用。
2. 一台输入 `alice`，另一台输入 `bob`。为本次测试新选一个共享邀请码，并在两台设备上输入相同的值。双方都会加入 `lobby` 并使用默认的 Nostr 中继列表。
3. 在两个页面上查看连接和收到的消息。例如 Alice 的页面会显示 `Received from bob: hello`。

页面通过 CDN 加载本 README 对应的版本。两台设备都需要联网访问 CDN 和共同的 Nostr 中继。如果一直显示 `Joining lobby…`，请检查能否访问中继列表和中继。如果双方都已加入但仍在等待，请检查邀请码，并尝试使用同一个网络。遇到网络限制时请参阅 [排查对等节点无法直连的问题](#排查对等节点无法直连的问题)。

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
  } = await import("https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js");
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

运行示例时请安装指定版本。npm 的 dist-tag 指向各发布渠道的最新版本。

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.10  # 本 README 对应的版本
npm install @tik-choco/mistlib@beta                       # 最新的 beta，每次发布 beta 都会变化
npm install @tik-choco/mistlib                            # 最新的 stable（`latest`），可能与本 README 的版本不同
```

不想引入构建流程？固定同一版本后直接从 CDN 引入：

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js";
```

面向游戏引擎和桌面应用，请从
[对应版本的发布页](https://github.com/tik-choco-lab/mistlib/releases/tag/v0.8.0-beta.10)
下载同一版本的原生构建。请通过标签打开预发布版本。`releases/latest` 只显示稳定版。

| 平台 | 文件 | 库 |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` —— 同一份 wasm 构建，供随项目分发 |

> [!IMPORTANT]
> 浏览器与原生的所有节点都请固定为同一版本，并一起升级。
> 版本不同的节点之间可能无法连接，或无法理解彼此的消息。

已发布的 npm、Release、Unity 和示例中哪些版本可以互相通信，以及 Unity Editor Play Mode 的限制，请参阅
[COMPATIBILITY.md](COMPATIBILITY.md)（英文）。托管的教程、演示以及 mistlib-examples 的封装可能加载比本 README
更旧的引擎，将自己的应用与它们连接前请先在该文档中确认。

Unity、Python 和 JavaScript 的封装以及可运行的示例位于
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples)。

### Unity

Unity 有两个软件包。请根据应用需要通信的节点来选择。

| Unity 应用的通信对象 | 使用 |
| --- | --- |
| 浏览器、托管演示、Python 或其他 Unity 应用。**新项目推荐使用** | mistlib-examples 中的 Unity 封装（C# API 为 `MistLib.MistEngine`）。从 [在 Unity 和浏览器之间收发消息](https://github.com/tik-choco-lab/mistlib-examples/blob/main/README.zh-CN.md#在-unity-和浏览器之间收发消息) 开始 |
| 仅限使用 mistlib-unity 内置引擎的 Unity 或原生节点 | [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity)（C# API 为 `TikChoco.MistLib.MistClient`），通过 Git URL 安装 |

两个软件包都名为 `com.tik-choco.mistlib`，但 C# API 不同，一个项目只能安装其中一个。
各自加载的引擎版本以及能与哪些节点通信，请参阅 [COMPATIBILITY.md](COMPATIBILITY.md)（英文）。
请把与浏览器的首次消息交换，和在同一个 Editor 中反复进入 Play Mode，作为两个独立的步骤分别确认。
两者的步骤见 [Unity 确认步骤](skills/mistlib/references/unity.md)（英文）。

### AI 编程助手

[`mistlib` 智能体技能](skills/mistlib/SKILL.md)（英文）告诉编程助手应选择哪个软件包、固定哪个版本，以及如何检查 Unity 集成。
其内容与 COMPATIBILITY.md 和本 README 保持一致。可以用 `npx skills add tik-choco-lab/mistlib` 安装，
或把 `skills/mistlib` 目录复制到助手读取的技能目录中（例如 Claude Code 的 `.claude/skills/`）。

### 已验证的范围

我们在一台 Linux 电脑内（回环网络、本地 Nostr 中继、不使用 STUN 或 TURN）确认：已发布的 0.8.0-beta.6 版本中，
浏览器节点和原生节点在每次试验中都完成了连接和消息收发。对浏览器与原生的 4 种组合各试验 10 次，
mistlib-examples 使用已发布的 Web 封装对每种组合各试验 100 次。在 0.8.0-beta.6 及更早的版本中，以相同的节点 ID
重新加入或重启后，最初的消息会延迟约 8 秒，因此使用这些版本时每次加入请使用新的节点 ID。0.8.0-beta.7 已包含修复。
已发布的 0.8.0-beta.7 npm 包和 Linux 原生库也用同样的方法测量过（原生与 Chromium 节点，各 10 次），
重新加入或重启后消息在 100 毫秒内送达。在线演示、已发布的 Web 封装和 mistlib-examples 仍加载 0.8.0-beta.6。

尚未评估：两台设备、真实网络与 NAT、公共中继、TURN、Unity Editor、Windows、macOS，以及 Chromium
以外的浏览器。详细信息和重新运行的方法请参阅 [CONNECTIVITY.md](CONNECTIVITY.md) 和
[COMPATIBILITY.md](COMPATIBILITY.md)（英文）。

## 用法

```js
import init, {
  init_with_config, join_room_async, update_position, send_message,
  register_event_callback, get_version, get_build_info, MistEvent, Delivery,
} from "@tik-choco/mistlib";

await init();
console.log("MistLib", get_version(), JSON.parse(get_build_info()));

init_with_config("alice", JSON.stringify({
  signaling: {
    mode: "nostr_auto", // 默认值：先尝试本地中继，均连不上时才使用其他中继
    nostr: {
      relays: ["wss://relay.example.com"],
      inviteSalt: "my-app-2026",     // salt 与 code 相同的节点之间才能互相发现
      inviteCode: "a-shared-secret", // 请设置自己的值，内置默认值仅为占位
    },
  },
  aoiRange: 20.0,
}));

register_event_callback((eventType, fromId, payload, roomId) => {
  if (eventType === MistEvent.PeerConnected) console.log("peer joined:", fromId); // 节点已连接
});

await join_room_async("lobby");
update_position(0.0, 1.5, 0.0);
send_message("", new TextEncoder().encode("hello"), Delivery.Reliable); // "" 为广播
```

角色移动时请调用 `update_position` —— 它驱动着拓扑结构与兴趣区域的计算。

## API

下表列出主要函数。完整的 WASM API 见包内的 `mistlib_wasm.d.ts`、
[核心接口](mistlib-wasm/src/ffi.rs)和[存储接口](mistlib-wasm/src/storage.rs)。
完整的 C ABI 见[原生导出函数](mistlib-native/src/ffi.rs)。

`send_message` 的目标为空时会向所有已加入的房间广播。WASM 的 `get_neighbors()`
会合并这些房间的邻居信息。需要指定房间时，请使用 `*_in_room` 函数。

### WASM (JavaScript)

| 函数 | 行为 |
| --- | --- |
| `init_with_config(id: string, config: string): boolean` | 创建节点。配置无效时返回 `false` |
| `set_config(data: string): boolean` / `get_config(): string` | 修改或读取配置（JSON） |
| `join_room(room_id: string): void` | 加入房间。用其他 ID 再次调用即可同时加入多个房间 |
| `join_room_async(room_id: string): Promise<any>` | 同上，房间可用后 resolve |
| `leave_room(room_id?: string \| null): void` | 离开指定房间或取消正在进行的加入。两者都不存在时抛出异常 |
| `leave_room_async(room_id: string): Promise<any>` | 离开指定房间。重新加入前请等待清理完成 |
| `leave_all_rooms(): void` | 离开所有房间，并取消正在进行的加入 |
| `update_position(x: number, y: number, z: number): void` | 向所有已加入的房间上报自身位置 |
| `update_position_in_room(room_id: string, x: number, y: number, z: number): void` | 同上，仅限指定房间。未加入时抛出异常 |
| `send_message(target_id: string, data: Uint8Array, method: number): void` | 发送给某个节点，或以 `""` 广播 |
| `send_message_in_room(room_id: string, target_id: string, data: Uint8Array, method: number): void` | 经由指定房间发送。未加入时抛出异常 |
| `get_neighbors(): string` / `get_all_nodes(): string` | 以 JSON 获取当前视图 |
| `get_neighbors_in_room(room_id: string): string` / `get_all_nodes_in_room(room_id: string): string` | 以 JSON 获取指定房间的邻居和节点信息。尚未加入该房间时抛出异常 |
| `set_node_identity(publicKey: Uint8Array, sign: Function): string` / `clear_node_identity(): void` | 在加入房间前调用，设置返回的节点 ID 所对应的 Ed25519 密钥。`sign(message)` 返回签名或其 `Promise`。其他成员无法冒用该 ID，对方直接收到的消息中 `senderAuth` 为 `1` |
| `node_id_for_public_key(publicKey: Uint8Array): string` | 返回与 Ed25519 公钥对应的节点 ID |
| `register_event_callback(callback: Function): void` | 以 `callback(eventType, fromId, payload, roomId, via, senderAuth)` 接收节点、兴趣区域与房间事件。除非 `senderAuth` 为 `1`，否则不要把 `fromId` 用作授权依据 |
| `storage_add(name: string, data: Uint8Array): Promise<string>` | 调用时复制 `data` 并保存，resolve 为其内容 ID（CID） |
| `storage_add_owned(name: string, data: Uint8Array): Promise<string>` | 调用时不复制，而是取得 `data` 底层缓冲区的所有权并保存。参见下方说明 |
| `storage_add_pinned_owned(name: string, data: Uint8Array): Promise<string>` | 与 `storage_add_owned` 相同，并在保存的同时固定（pin）数据块，使其不会被自动淘汰 |
| `storage_get(root_cid: string): Promise<Uint8Array>` | 按 CID 获取数据块 |
| `get_version(): string` / `get_build_info(): string` | 发布版本，以及描述已加载构建的 JSON |

默认请使用 `storage_add`：它在返回前复制 `data`，因此缓冲区可以立即重用。
`_owned` 形式用于在处理大数据时省去这次完整复制（仍需将数据复制到 Wasm 内存）。
在确认没有其他代码使用同一缓冲区之前，不要直接替换：

- 接受输入时，即使 `data` 只是部分视图，也会同步分离底层的**整个** `ArrayBuffer`。
  该缓冲区的所有视图都将不可用，但只保存 `data` 范围内的字节。
- 一旦接受，即使之后写入失败，所有权也不会归还。如需重试，请重新读取源数据或自行保留副本。
- 如果缓冲区无法转移（例如 `SharedArrayBuffer`、已分离的缓冲区或不支持转移的运行环境），
  Promise 会被 reject，绝不会回退为复制。

WASM 中已弃用、但在本版本中仍可使用的函数：

| 函数 | 行为 | 替代 |
| --- | --- | --- |
| 无参数的 `leave_room()`，或房间 ID 为 `null` / `undefined` | 离开所有房间，并仅警告一次 | `leave_all_rooms()` |
| `leave_room_id(room_id: string): void` | `leave_room(room_id)` 的别名 | `leave_room(room_id)` |
| `leave_room_id_async(room_id: string): Promise<any>` | `leave_room_async(room_id)` 的别名 | `leave_room_async(room_id)` |

### 原生 C ABI

字符串使用 UTF-8，二进制数据使用原始字节。两者都按 `(指针, 字节长度)` 传递，
无需结尾的 NUL。邻居和节点信息通过事件获取。

| 符号 | 行为 |
| --- | --- |
| `bool init_with_config(const uint8_t* id_ptr, size_t id_len, const uint8_t* config_ptr, size_t config_len)` | 创建节点。配置无效时返回 `false` |
| `void set_config(const uint8_t* data, size_t len)` | 修改配置（JSON） |
| `void join_room(const uint8_t* room_ptr, size_t room_len)` | 加入房间 |
| `void leave_room_id(const uint8_t* room_ptr, size_t room_len)` | 名称已弃用。离开指定房间或取消正在进行的加入。找不到该房间时不执行操作 |
| `void leave_all_rooms(void)` | 离开所有房间，并取消正在进行的加入 |
| `void leave_room(void)` | 已弃用。与 `leave_all_rooms` 相同，离开**所有**房间 |
| `void update_position(float x, float y, float z)` | 向所有已加入的房间上报自身位置 |
| `void update_position_in_room(const uint8_t* room_ptr, size_t room_len, float x, float y, float z)` | 同上，仅限指定房间 |
| `void send_message(const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | 发送给某个节点，或以空 target 广播 |
| `void send_message_in_room(const uint8_t* room_ptr, size_t room_len, const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | 经由指定房间发送；未加入时记录日志且不发送 |
| `void register_event_callback(EventCallback cb)` | `void cb(uint32_t type, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`。传入 `NULL` 即取消注册（0.8.0-beta.7 及以后）。调用返回时，旧回调已不在执行，之后也不会再被调用 |
| `void register_event_callback_v2(EventCallbackV2 cb)` | `void cb(uint32_t type, const uint8_t* room, size_t room_len, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`。两者都注册时都会被调用。同样可传入 `NULL` 取消注册 |
| `uint32_t storage_add(const uint8_t* name_ptr, size_t name_len, const uint8_t* data_ptr, size_t data_len, uint8_t* cid_buffer, size_t cid_buffer_len)` | 保存数据块并写入 CID。返回 CID 长度；失败或缓冲区不足时返回 `0` |
| `uint32_t storage_get(const uint8_t* cid_ptr, size_t cid_len, uint8_t* buffer, size_t buffer_len)` | 获取数据块。返回写入的字节数；缓冲区不足时返回所需长度；失败时返回 `0` |
| `uint32_t get_config(uint8_t* buffer, size_t buffer_len)` | 写入配置 JSON，返回其长度；缓冲区不足时返回 `0` |
| `uint32_t get_version(uint8_t* buffer, size_t buffer_len)` / `uint32_t get_build_info(uint8_t* buffer, size_t buffer_len)` | 写入版本或构建 JSON。缓冲区不足时不复制，返回所需长度 |

按房间退出的原生 `leave_room(const uint8_t*, size_t)` 计划在未来版本中提供。
离开指定房间请使用 `leave_room_id`，离开所有房间请使用 `leave_all_rooms`。

`get_build_info()` 返回包含 `version`、`commit`、`dirty`、`profile` 和 `target` 的 JSON 字符串。
即使发布版本相同，也可以确认其对应的源代码提交以及是否包含本地修改。

**投递模式** —— 描述连接正常持续期间的重传与顺序特性。
`Delivery.Reliable`（`0`）会重传丢失的数据并保持顺序；`Delivery.UnreliableOrdered`
（`1`）可能丢失但绝不乱序；`Delivery.Unreliable`（`2`）可能丢失或乱序，延迟最低。
`Delivery.ReliableUnordered`（`3`）会重传丢失的数据，但不保证顺序；可选通道不可用时回退到可靠有序通道。
事件 ID 同样可以从 `MistEvent` 取得。

任何模式都不保证消息能跨越断线或重连送达，也不表示对方应用已处理完消息。
如有需要，请在应用层设计消息 ID、ACK（确认）、重发和去重。

## 配置

传给 `init_with_config`（或之后调用 `set_config`）的 JSON 对象。未指定的项保持默认值，
`get_config()` 会输出当前生效的配置，想确认有哪些键、各自是什么值，看它最快。

| 键 | 默认值 | 含义 |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` 先尝试环回地址上的中继，均无法连接时再使用其他中继；`"nostr"` 连接所有中继；`"websocket"` 使用 WebSocket 信令 |
| `signaling.nostr.relays` | *(空)* | 用于节点发现的中继。留空时会在启动阶段联网获取中继列表，若想自行掌控请显式指定 |
| `signaling.nostr.inviteSalt` / `inviteCode` | 占位值 | 将发现范围限定到你的应用的共享密钥。占位值是公开的，使用它们时 mistlib 只连接本机回环中继。请设置自己的值，并为 `inviteCode` 使用较长的随机值 |
| `aoiRange` | `10.0` | 视为「附近」的半径（世界单位） |
| `maxConnectionCount` | `30` | 同时连接数的上限 |
| `hopCount` | `2` | 消息中继的最大跳数 |
| `maxMessageBytes` | `65536` | 单条消息的拒收阈值 |
| `storageMaxCapacityMb` | `8192` | 内容寻址存储的本地容量预算 |
| `iceServers` | 3 个公共 STUN | WebRTC 的 ICE 服务器。需要 TURN 时替换此项 |

### 排查对等节点无法直连的问题

默认的 `iceServers` 包含三个公共 STUN 服务器，不包含 TURN 服务器。STUN 帮助对等节点建立直连。移动网络、运营商级 NAT（CGNAT）或防火墙导致无法直连时，TURN 服务器可以中继流量。

1. 确认两个节点使用相同的邀请码加入了同一房间。让同一对节点换个网络重试。如果换网后能连接，但使用手机热点或企业网络时一直等待，请尝试 TURN。
2. 在两个节点上，将示例中的 `iceServers` 数组加入传给 `init_with_config` 的 JSON。该数组会替换默认列表，因此请保留仍需使用的 STUN 服务器。将 TURN URL、`username` 和 `credential` 替换为两个节点都能访问的 TURN 服务器所提供的值。如果 UDP 被封锁，请使用服务器提供的 TCP 或 TLS 端点，例如 `turns:turn.example.com:443`。如果网络要求使用代理，还需为原生节点设置 `HTTPS_PROXY`。原生节点需要 0.8.0-beta.10 或更高版本才支持这两项。详见 [Networks that block UDP or require a proxy](CONNECTIVITY.md#networks-that-block-udp-or-require-a-proxy)。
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

一系列浏览器应用通过 mistlib 以点对点方式共享状态 —— [TC Space](https://tik-choco.github.io/tc-space/)、[TC Town](https://tik-choco.github.io/tc-town/)、[TC Chat](https://tik-choco.github.io/tc-chat/)、[TC Storage](https://tik-choco.github.io/tc-storage/) 等。可从 [TC Home](https://tik-choco.github.io/tc-home/) 浏览全部。

## 状态

仍在积极开发中，API 尚未稳定。每次发布都会打标签，但 wire 协议可能在版本之间发生变化。

## 许可

[Mozilla Public License 2.0](LICENSE)
