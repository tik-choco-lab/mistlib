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

作りたいものに合う行から始めてください。どの方法も同じエンジンを使うため、バージョンとピア発見の設定をそろえれば、ブラウザー、Unity、ネイティブのピアが同じルームに参加できます。

最短の道筋は「読む → 試す → 組み込む」です。記事「[ブラウザで P2P マルチプレイゲームを作る](https://tik-choco.com/ja/p2p-multiplayer-game/)」を読み、公開中の [5 分チュートリアル](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)と[ゲームデモ](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/)で試してから、[導入](#導入)に進みます。

| やりたいこと | 始める場所 |
| --- | --- |
| インストールせずに 2 つのピアでメッセージを送り合う | 公開中の [5 分チュートリアル](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)。ルームのリンクを別のタブか別の端末で開き、メッセージを送ります。続けて最大 4 人の[共有ボードのゲームデモ](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/)を試せます |
| ブラウザーで小規模なマルチプレイゲームを試作する | [マルチプレイ導入ガイド](https://tik-choco-lab.github.io/mistlib-examples/examples/web/p2p-multiplayer.html)（英語）と、下の [P2P マルチプレイゲーム](#p2p-マルチプレイゲーム)の例 |
| Web アプリに MistLib を組み込む | npm またはバージョンを固定した CDN の URL から[導入](#導入) |
| Unity で使う | ブラウザーとメッセージを交換するなら [mistlib-examples の Unity ラッパー](https://github.com/tik-choco-lab/mistlib-examples#exchange-messages-between-unity-and-a-browser)（`MistEngine`、エンジン 0.8.0-beta.6）。Unity 同士だけなら実験的な [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity#readme) パッケージ（`MistClient`、エンジン 0.7.1）。この 2 つはエンジンが異なり、組み合わせての利用は未対応です。[Unity パッケージ](COMPATIBILITY.md#unity-packages)を参照 |
| Python、C/C++、その他のエンジンで使う | [Releases](https://github.com/tik-choco-lab/mistlib/releases/latest) のネイティブライブラリと、[mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme) のラッパーとサンプル |
| MistLib を使った完成アプリを見る | [mistlib を使っているもの](#mistlib-を使っているもの) |

AI コーディングエージェントを使う場合は、[llms.txt](llms.txt) を読ませるか、[エージェント向け Skills](skills/README.md) を導入してください。バージョンの固定、Unity の 2 つの経路、最初のメッセージ交換の確認方法をまとめています。

[MistNet](https://github.com/tik-choco-lab/mistnet) を使っていた場合: MistNet は以前の Unity 専用ライブラリです。MistLib はその後に作られた、ブラウザーとネイティブアプリにも対応するライブラリです。新しいプロジェクトでは MistLib を使ってください。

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

## ユースケース

### P2P マルチプレイゲーム

専用ゲームサーバーを立てずに遊ぶ少人数の対戦や協力プレイに使えます。各プレイヤーがルームに参加し、ピア間で状態を交換します。次の更新で上書きできる座標には `Delivery.UnreliableOrdered` を、準備完了の通知など順序どおりに届けたいイベントには `Delivery.Reliable` を使います。

- 大人数の対戦で全員が互いの状態を高頻度で受け取る設計では、帯域や接続数が制約になります。AOI で近くのピアを優先できます。想定する人数と更新頻度で検証してください。
- サーバーがシミュレーションの最終決定権を持つ構成や、強力なチート対策が必要な競技ゲームには、ピアだけの構成は向きません。シミュレーション、状態の検証、最終決定権の管理はゲーム側で実装します。
- この例では、ピアの発見に双方がアクセスできる Nostr リレーが必要です。既定の STUN は直接接続を支援します。制約の厳しい NAT やファイアウォールでは、到達可能な TURN リレーの設定が必要になる場合があります。詳細は [ピアが直接接続できないとき](#ピアが直接接続できないとき) を参照してください。

以下を `index.html` として保存し、[1 ファイルの例](#1-ファイルの例)と同じ方法で配信します。2 つのタブで異なるプレイヤー ID と、新しい共通の招待コードを入力します。左右の矢印キーで座標を変えると、もう一方のタブにも反映されます。公開ゲームデモは [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples#readme) を参照してください。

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

## 1 ファイルの例

<a id="5-分チュートリアル"></a>
公開中の [5 分チュートリアル](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)はブラウザーだけで試せます。この節は同じ内容を 1 つの HTML ファイルにしたもので、自分で保存して配信し、コードを読んだり変えたりするときに使います。招待のソルトとルーム（`lobby`）が異なるため、公開中のチュートリアルやデモとは接続しません。

1. 各端末で下のコードを専用ディレクトリに `index.html` として保存します。そのディレクトリで `python3 -m http.server 8000 --bind 127.0.0.1` を実行し、ブラウザで `http://localhost:8000` を開きます。1 台のブラウザでタブを 2 つ開いて試すこともできます。
2. 一方で `alice`、もう一方で `bob` を入力します。この試行用に招待コードを決め、両方に同じコードを入力します。両方とも `lobby` に参加し、既定の Nostr リレー一覧を使います。
3. 両方のページで接続と受信を確認します。たとえば Alice 側には `Received from bob: hello` と表示されます。

このページは CDN のベータ版を使います。両方の端末で CDN と共通の Nostr リレーにアクセスできる必要があります。`Joining lobby…` のままなら、リレー一覧とリレーへのアクセスを確認してください。参加後も待機が続く場合は、招待コードを確認し、同じネットワークでも試してください。接続制限のあるネットワークについては [ピアが直接接続できないとき](#ピアが直接接続できないとき)を参照してください。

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

接続したい相手に合わせてバージョンを選んでください。同じルームのピアはすべて同じバージョンである必要があります。

| チャンネル | バージョン | 使う場面 |
| --- | --- | --- |
| `beta` | `0.8.0-beta.6` | まずはこちら。公開中のチュートリアル、ゲームデモ、mistlib-examples の Web・Python・Unity ラッパーと接続する場合。Web ラッパーの組は `@tik-choco/mistlib-web@0.3.1-beta.7` です |
| `latest` | `0.7.3` | 接続相手がすべて自分のアプリで、安定版のチャンネルを使いたい場合。チュートリアルやデモとは接続しません |

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.6
# 安定版。チュートリアルやデモとは接続しない
npm install --save-exact @tik-choco/mistlib@0.7.3
```

ブラウザのモジュールから、チュートリアルと同じバージョンを CDN 経由で読み込む例です。

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.6/mistlib_wasm.js";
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

公開中の npm・リリース・Unity・サンプルのどのバージョン同士が通信できるか、Unity Editor の Play Mode
に関する制約は [COMPATIBILITY.md](COMPATIBILITY.md)（英語）にまとめている。

Unity・Python・JavaScript のラッパーと動作するサンプルは
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples) にある。

### 検証済みの範囲

1 台の Linux PC の中（ループバック、ローカルの Nostr リレー、STUN・TURN なし）で、公開版 0.8.0-beta.6 の
ブラウザーとネイティブのピアが、すべての試行で接続とメッセージのやり取りに成功しています。このリポジトリでは
ブラウザーとネイティブの 4 つの組をそれぞれ 10 回、mistlib-examples では公開中の Web ラッパーで各組 100 回
試しました。公開中のどの版でも、同じノード ID で入り直すか再起動すると最初のメッセージが約 8 秒遅れるため、
参加するたびに新しいノード ID を使ってください。修正は `develop` にあり、まだリリースしていません。

まだ評価していないもの: 2 台の端末、実際のネットワークと NAT、公開リレー、TURN、Unity Editor、Windows、
macOS、Chromium 以外のブラウザー。詳細と再実行の手順は [CONNECTIVITY.md](CONNECTIVITY.md) と
[COMPATIBILITY.md](COMPATIBILITY.md)（英語）にあります。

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

### ピアが直接接続できないとき

既定の `iceServers` には公開 STUN サーバーが 3 台含まれ、TURN サーバーは含まれません。STUN はピアの直接接続を支援します。モバイル回線、キャリアグレード NAT（CGNAT）、ファイアウォールなどで直接接続できない場合は、TURN サーバーが通信を中継します。

1. 両方のピアが同じ招待コードで同じルームに参加していることを確認します。同じピアを別のネットワークで試し、そこで接続できてもテザリングや社内ネットワークでは待機が続く場合は、TURN を試します。
2. 両方のピアで、`init_with_config` に渡す JSON に例の `iceServers` 配列を追加します。既定の一覧を置き換えるため、引き続き使う STUN サーバーも含めます。TURN の URL、`username`、`credential` は、両方のピアから到達できる TURN サーバーの値に置き換えます。UDP が遮断されている場合、ブラウザーのピアは、サーバーが対応していれば `turn:turn.example.com:3478?transport=tcp` のような TCP の TURN 接続先を使えます。ネイティブのピアが TURN サーバーに接続するには、現在 UDP が必要です。
3. 両方のピアを再起動してルームに入り直し、一方から送ったメッセージがもう一方に届くことを確認します。

```json
{
  "iceServers": [
    { "urls": ["stun:stun.l.google.com:19302"] },
    { "urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "pass" }
  ]
}
```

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
