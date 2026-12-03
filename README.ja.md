<div align="center">

# mistlib

**ブラウザとネイティブアプリ向けの P2P 通信基盤**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · 日本語 · [简体中文](README.zh.md)

</div>

## すぐ試す

- [実行できるサンプル](https://github.com/tik-choco-lab/mistlib-examples#readme)
- [5 分チュートリアル](#5-分チュートリアル)

MistLib は、メッセージング、共有ストレージ、メディアを使った P2P アプリを開発するための Rust ライブラリです。ブラウザ向けには WebAssembly、ゲームエンジンやデスクトップアプリ向けにはネイティブライブラリを提供します。ピアの発見には Nostr リレーを使うため、専用のシグナリングサーバーを運用する必要はありません。

## 特徴

|  |  |
| --- | --- |
| **通信方式** | ブラウザでは WebRTC を使用。ネイティブピア同士は ICE+QUIC での接続も可能 |
| **メッセージング** | ピアへの個別送信やブロードキャストに対応。信頼性の有無を選択可能 |
| **マルチルーム** | 1 プロセスで複数の独立したルームに参加 |
| **共有ストレージ** | コンテンツアドレス指定の blob をピア間で複製し、ブラウザではオリジン専用ファイルシステム（OPFS）に永続化 |
| **メディア** | WebRTC で音声・映像トラックを送信 |
| **大人数向けの 3D オーバーレイ** | AOI（関心領域）で近くのピアを優先。接続数の上限（既定で 1 ノードあたり 30、変更可）とオーバーレイ上の中継で大規模な共有空間に対応 |

## 5 分チュートリアル

1. 各端末で下のコードを専用ディレクトリに `index.html` として保存します。そのディレクトリで `python3 -m http.server 8000 --bind 127.0.0.1` を実行し、ブラウザで `http://localhost:8000` を開きます。1 台のブラウザでタブを 2 つ開いて試すこともできます。
2. 一方で `alice`、もう一方で `bob` を入力します。この試行用に招待コードを決め、両方に同じコードを入力します。両方とも `lobby` に参加し、既定の Nostr リレー一覧を使います。
3. 両方のページで接続と受信を確認します。たとえば Alice 側には `Received from bob: hello` と表示されます。

このページは CDN のベータ版を使います。両方の端末で CDN と共通の Nostr リレーにアクセスできる必要があります。`Joining lobby…` のままなら、リレー一覧とリレーへのアクセスを確認してください。参加後も待機が続く場合は、招待コードを確認し、同じネットワークでも試してください。接続制限のあるネットワークについては [NAT 越え](#nat-越え)を参照してください。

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

## 導入

安定版の配布タグは `latest` です。5 分チュートリアルと mistlib-examples は `beta` チャンネルの `0.8.0-beta.6` に固定しています。接続する両方のピアで同じバージョンを使ってください。

```sh
npm install --save-exact @tik-choco/mistlib@0.7.3
# ベータ版
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.6
```

ブラウザのモジュールから安定版を CDN 経由で読み込む例です。

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.7.3/mistlib_wasm.js";
```

ゲームエンジンやデスクトップアプリ向けには、
[Releases](https://github.com/tik-choco-lab/mistlib/releases/latest) からネイティブビルドを取得する。

| 環境 | アセット | ライブラリ |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` — 同じ wasm ビルド。自前で同梱する場合に |

> [!IMPORTANT]
> バージョンは必ず固定すること。オーバーレイの wire プロトコルはリリース間で変わりうるため、
> ひとつのデプロイに参加するピアは全員同じバージョンである必要がある。

Unity・Python・JavaScript のラッパーと動作するサンプルは
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples) にある。

## API

| 呼び出し | 役割 |
| --- | --- |
| `init_with_config(id, json)` | ノードを生成する。設定が不正なら `false` を返す |
| `join_room_async(id)` / `leave_room(id)` (Wasm), `join_room(ptr,len)` / `leave_room_id(ptr,len)` (native) | 指定ルームへの参加・退出 |
| `leave_all_rooms()` | 全ルームから退出 |
| `update_position(x, y, z)` | 自分の位置を報告する |
| `send_message(target, bytes, delivery)` | 特定のピアへ、または `""` でルーム全体へ送信 |
| `get_neighbors()` / `get_all_nodes()` | 現在のルームの見え方を JSON で取得 |
| `storage_add(name, bytes)` / `storage_get(cid)` | コンテンツアドレス指定ストレージ |
| `register_event_callback(fn)` | ピア・AOI・ルームのイベント |
| `get_version()` / `get_build_info()` | リリース版と、実際にロードしたビルドの情報を取得 |

WASM の `leave_room_id(id)` は非推奨 alias。引数なし `leave_room()` は全ルーム退出を維持し、一度だけ警告します。native は非推奨の `void leave_room(void)`（全ルーム）と `void leave_room_id(const uint8_t*, size_t)` を維持します。

`get_build_info()` は `version`、`commit`、`dirty`、`profile`、`target` を含む JSON 文字列を返す。
同じリリース版でも、基準になったコミットとローカル変更の有無を確認できる。

ルームを指定しない版は、参加中の全ルームに対して働く。`send_message("", …)` は全ルームへ
ブロードキャストし、`get_neighbors()` は全ルームの見え方を統合して返す。複数ルームを扱う
アプリはルーム ID を渡す `*_in_room` 版を使うこと。

ネイティブライブラリは C ABI を使い、文字列は `(ポインタ, 長さ)` の組で渡します。
近隣ノードと全ノードの一覧はイベントで受け取ります。ルームを指定する関数は [ネイティブ API](mistlib-native/src/ffi.rs) を参照してください。

Native の `get_version` / `get_build_info` は呼び出し側バッファへ書き込み、バッファが
小さい場合はコピーせず必要なバイト長を返す。長さ0で必要長だけを問い合わせられる。

**配送モード** — `Delivery.Reliable`（`0`）は到達し順序も保つ。
`Delivery.UnreliableOrdered`（`1`）は欠落しうるが順序は乱れない。
`Delivery.Unreliable`（`2`）は欠落・順序入れ替わりを許す代わりに遅延が最小。
`Delivery.ReliableUnordered`（`3`）は完全 reliable・順序保証なし。対応 channel が利用できない場合は reliable ordered に fallback する。
イベント ID も同様に `MistEvent` から取れる。

## 設定

`init_with_config`（または後から `set_config`）に渡す JSON オブジェクト。省略した項目は既定値の
まま。`get_config()` は現在有効な設定をそのまま吐き出すので、どのキーが何になっているかを
確かめるのが一番早い。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` はローカル relay を優先、`"nostr"` は全 relay に接続、`"websocket"` は WebSocket シグナリングを使用 |
| `signaling.nostr.relays` | *(空)* | ピア発見に使うリレー。空のままだと起動時にネットワーク越しにリレー一覧を取得しに行くので、経路を自分で握りたければ明示すること |
| `signaling.nostr.inviteSalt` / `inviteCode` | プレースホルダ | 発見範囲をアプリ単位に区切る共有秘密 |
| `aoiRange` | `10.0` | 「近い」とみなす半径（ワールド単位） |
| `maxConnectionCount` | `30` | 同時接続数の上限 |
| `hopCount` | `2` | メッセージ中継の最大ホップ数 |
| `maxMessageBytes` | `65536` | 1 メッセージあたりの拒否閾値 |
| `storageMaxCapacityMb` | `8192` | コンテンツアドレス指定ストレージのローカル上限 |
| `iceServers` | 公開 STUN 3本 | WebRTC の ICE サーバ。TURN を足すならここを差し替える |

### NAT 越え

既定の `iceServers` は運用者の異なる公開 STUN 3本で、片方が塞がれた網でも
server-reflexive 候補が得られるようにしてある。ただし STUN では**対称 NAT を越えられない**。
それには TURN 中継が要るが、中継は実費で帯域を食うため既定には入れていない。必要なら
自前のものを渡すこと。

```json
{
  "iceServers": [
    { "urls": ["stun:stun.l.google.com:19302"] },
    { "urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "pass" }
  ]
}
```

TURN 無しでは、一定割合のピア同士が接続できないことを見込んでおくこと。

## ソースからのビルド

ツールチェインのバージョンは `rust-toolchain.toml` で固定してあり、`rustup` が自動で読む。

```sh
cargo build --release -p mistlib-native                        # .so / .dll / .dylib
cd mistlib-wasm && wasm-pack build --target web --release      # pkg/
```

## mistlib を使っているもの

複数のブラウザアプリが mistlib で状態を P2P 共有している — [TC Space](https://tik-choco.github.io/tc-vrsns2/)、[TC Town](https://tik-choco.github.io/tc-town/)、[TC Chat](https://tik-choco.github.io/tc-chat/)、[TC Storage](https://tik-choco.github.io/tc-storage/) ほか。一覧は [TC Home](https://tik-choco.github.io/tc-home/) から。

## ステータス

開発途上であり、API はまだ安定していない。リリースにはタグを打っているが、wire プロトコルは
リリース間で変わりうる。

## ライセンス

[Mozilla Public License 2.0](LICENSE)
