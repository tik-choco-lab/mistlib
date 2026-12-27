<div align="center">

# mistlib

**ブラウザとネイティブアプリ向けの P2P 通信基盤**

[![npm](https://img.shields.io/npm/v/@tik-choco/mistlib?logo=npm&logoColor=white&label=npm&color=cb3837)](https://www.npmjs.com/package/@tik-choco/mistlib)
[![release](https://img.shields.io/github/v/release/tik-choco-lab/mistlib?label=release&color=2f6feb)](https://github.com/tik-choco-lab/mistlib/releases/latest)
[![CI](https://img.shields.io/github/actions/workflow/status/tik-choco-lab/mistlib/ci.yml?branch=main&label=CI)](https://github.com/tik-choco-lab/mistlib/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · 日本語 · [简体中文](README.zh.md)

</div>

MistLib は、メッセージング、共有ストレージ、メディアを使った P2P アプリを開発するための Rust ライブラリです。ブラウザ向けには WebAssembly、ゲームエンジンやデスクトップアプリ向けにはネイティブライブラリを提供します。ピアの発見には Nostr リレーを使うため、専用のシグナリングサーバーを運用する必要はありません。

この README の対象は **mistlib v0.8.0-beta.10**。

## すぐ試す

作りたいものに合う行から始めてください。

| やりたいこと | 入口 |
| --- | --- |
| インストールせずに今すぐ試す | [公開中の 5 分チュートリアル](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/)：開いて **Room link** を選び、別のタブか端末で開いてメッセージを交換します |
| 同じ流れを自分の HTML ファイルで動かす | [5 分チュートリアル](#5-分チュートリアル)：HTML ファイルを 1 つ保存してローカルで配信し、ブラウザの 2 つのタブで開きます。ビルドやアカウントは不要です |
| Web ページや Web アプリに P2P を組み込む | WebAssembly パッケージを CDN または npm から読み込みます。[導入](#導入) と [使い方](#使い方) を参照 |
| 小さな P2P ゲームを試作する | 公開中の [共有ボードゲーム](https://tik-choco-lab.github.io/mistlib-examples/examples/web/game/) を友人と遊んでから、[P2P マルチプレイゲーム](#p2p-マルチプレイゲーム) を土台にします |
| Unity、Python、JavaScript ラッパーを使う | [mistlib-examples](https://github.com/tik-choco-lab/mistlib-examples/blob/main/README.ja.md)：ラッパー、実行できるデモ、Unity とブラウザをつなぐ手順。どの Unity パッケージを使うかは [Unity](#unity) を参照 |
| C、C++、他のエンジンにネイティブライブラリを組み込む | [導入](#導入) からネイティブビルドを入手し、[ネイティブ C ABI](#ネイティブ-c-abi) を呼び出します |
| MistLib で作られたアプリを見る | [mistlib を使っているもの](#mistlib-を使っているもの) |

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

P2P ゲームでプレイヤー同士がつながる仕組みや、サーバー型と比べた向き不向きは、tik-choco.com の解説記事 [P2P ゲームとは？](https://tik-choco.com/ja/p2p-multiplayer-game/) を参照してください。

- 大人数の対戦で全員が互いの状態を高頻度で受け取る設計では、帯域や接続数が制約になります。AOI で近くのピアを優先できます。想定する人数と更新頻度で検証してください。
- サーバーがシミュレーションの最終決定権を持つ構成や、強力なチート対策が必要な競技ゲームには、ピアだけの構成は向きません。シミュレーション、状態の検証、最終決定権の管理はゲーム側で実装します。
- この例では、ピアの発見に双方がアクセスできる Nostr リレーが必要です。既定の STUN は直接接続を支援します。制約の厳しい NAT やファイアウォールでは、到達可能な TURN リレーの設定が必要になる場合があります。詳細は [ピアが直接接続できないとき](#ピアが直接接続できないとき) を参照してください。

以下を `index.html` として保存し、[5 分チュートリアル](#5-分チュートリアル) と同じ方法で配信します。2 つのタブで異なるプレイヤー ID と、新しい共通の招待コードを入力します。左右の矢印キーで座標を変えると、もう一方のタブにも反映されます。公開中のデモは [MistLib デモ一覧](https://tik-choco-lab.github.io/mistlib-examples/examples/web/demos.ja.html) を参照してください。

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

## 5 分チュートリアル

コードを書く前に試すなら、[公開中のチュートリアル](https://tik-choco-lab.github.io/mistlib-examples/examples/web/tutorial/) を開いてください。以下は同じようなページを自分で作る手順です。公開中のチュートリアルとデモはまだエンジン 0.8.0-beta.6 を読み込むため、
この手順で作るページとは接続しません。接続できる版の組み合わせは
[COMPATIBILITY.md](COMPATIBILITY.md)（英語）を参照してください。

1. 各端末で下のコードを専用ディレクトリに `index.html` として保存します。そのディレクトリで `python3 -m http.server 8000 --bind 127.0.0.1` を実行し、ブラウザで `http://localhost:8000` を開きます。1 台のブラウザでタブを 2 つ開いて試すこともできます。
2. 一方で `alice`、もう一方で `bob` を入力します。この試行用に招待コードを決め、両方に同じコードを入力します。両方とも `lobby` に参加し、既定の Nostr リレー一覧を使います。
3. 両方のページで接続と受信を確認します。たとえば Alice 側には `Received from bob: hello` と表示されます。

このページは、この README が対象とする版を CDN から読み込みます。両方の端末で CDN と共通の Nostr リレーにアクセスできる必要があります。`Joining lobby…` のままなら、リレー一覧とリレーへのアクセスを確認してください。参加後も待機が続く場合は、招待コードを確認し、同じネットワークでも試してください。接続制限のあるネットワークについては [ピアが直接接続できないとき](#ピアが直接接続できないとき)を参照してください。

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

## 導入

例を試すときは対象バージョンを指定する。npm の dist-tag は各チャネルの最新版を指す。

```sh
npm install --save-exact @tik-choco/mistlib@0.8.0-beta.10  # この README が対象とする版
npm install @tik-choco/mistlib@beta                       # 最新の beta。beta のリリースごとに変わる
npm install @tik-choco/mistlib                            # 最新の stable（`latest`）。この README と版が違うことがある
```

ビルド工程を挟まないなら、同じ版を固定して CDN から直接 import してもよい。

```js
import init, { init_with_config } from "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.8.0-beta.10/mistlib_wasm.js";
```

ゲームエンジンやデスクトップアプリ向けには、同じ版のネイティブビルドを
[対象バージョンのリリース](https://github.com/tik-choco-lab/mistlib/releases/tag/v0.8.0-beta.10)
から取得する。プレリリースはタグから開く。`releases/latest` には stable のみが表示される。

| 環境 | アセット | ライブラリ |
| --- | --- | --- |
| Linux | `mistlib-native-linux-x86_64-v<version>.zip` | `libmistlib.so` |
| Windows | `mistlib-native-windows-x86_64-v<version>.zip` | `mistlib.dll` |
| macOS | `mistlib-native-macos-aarch64-v<version>.zip` | `libmistlib.dylib` |
| Web | `mistlib-wasm-v<version>.zip` | `pkg/` — 同じ wasm ビルド。自前で同梱する場合に |

> [!IMPORTANT]
> ブラウザもネイティブも、全ピアを同じ版に固定し、更新するときは一斉に上げること。
> 版の異なるピア同士は、接続できない、またはメッセージを解釈できないことがある。

公開中の npm・リリース・Unity・サンプルのどのバージョン同士が通信できるか、Unity Editor の Play Mode
に関する制約は [COMPATIBILITY.md](COMPATIBILITY.md)（英語）にまとめている。ホストされたチュートリアル・デモと
mistlib-examples のラッパーは、この README より古いエンジンを読み込むことがある。自分のアプリをつなぐ前にそこで確かめること。

Unity・Python・JavaScript のラッパーと動作するサンプルは
[**mistlib-examples**](https://github.com/tik-choco-lab/mistlib-examples) にある。

### Unity

Unity 用のパッケージは 2 つある。アプリが通信する相手で選ぶ。

| Unity アプリの通信相手 | 使うもの |
| --- | --- |
| ブラウザー、公開デモ、Python、ほかの Unity アプリ。**新規プロジェクトにはこちらを推奨** | mistlib-examples の Unity ラッパー（C# API は `MistLib.MistEngine`）。[Unity とブラウザでメッセージをやり取りする](https://github.com/tik-choco-lab/mistlib-examples/blob/main/README.ja.md#unity-とブラウザでメッセージをやり取りする)から始める |
| mistlib-unity が同梱するエンジンを使う Unity・ネイティブのピアだけ | [mistlib-unity](https://github.com/tik-choco-lab/mistlib-unity)（C# API は `TikChoco.MistLib.MistClient`）。Git URL で導入する |

どちらもパッケージ名は `com.tik-choco.mistlib` だが C# API が異なるので、1 つのプロジェクトには片方だけを入れる。
それぞれが読み込むエンジンの版と通信できる相手は [COMPATIBILITY.md](COMPATIBILITY.md)（英語）にある。
ブラウザーとの最初のメッセージ交換と、1 つの Editor での Play Mode の繰り返しは、別々の手順として確認する。
両方の手順は [Unity の確認手順](skills/mistlib/references/unity.md)（英語）にある。

### AI コーディングエージェント

[`mistlib` エージェントスキル](skills/mistlib/SKILL.md)（英語）は、選ぶパッケージ、固定する版、Unity 組み込みの確認方法をコーディングエージェントに伝える。
内容は COMPATIBILITY.md とこの README に合わせている。`npx skills add tik-choco-lab/mistlib` で導入するか、
`skills/mistlib` ディレクトリをエージェントが読むスキルのディレクトリ（Claude Code なら `.claude/skills/` など）にコピーする。

### 検証済みの範囲

1 台の Linux PC の中（ループバック、ローカルの Nostr リレー、STUN・TURN なし）で、公開版 0.8.0-beta.6 の
ブラウザーとネイティブのピアが、すべての試行で接続とメッセージのやり取りに成功しています。ブラウザーと
ネイティブの 4 つの組をそれぞれ 10 回、mistlib-examples では公開中の Web ラッパーで各組 100 回試しました。
0.8.0-beta.6 以前の版では、同じノード ID で入り直すか再起動すると最初のメッセージが約 8 秒遅れるため、
これらの版では参加するたびに新しいノード ID を使ってください。0.8.0-beta.7 には修正が入っています。
公開された 0.8.0-beta.7 の npm パッケージと Linux 用ネイティブライブラリも同じ方法で測定し（ネイティブと
Chromium のピア、各 10 回）、入り直しや再起動の後も 100 ミリ秒以内に届きました。公開中のデモ、公開中の
Web ラッパー、mistlib-examples はまだ 0.8.0-beta.6 を読み込みます。

まだ評価していないもの: 2 台の端末、実際のネットワークと NAT、公開リレー、TURN、Unity Editor、Windows、
macOS、Chromium 以外のブラウザー。詳細と再実行の手順は [CONNECTIVITY.md](CONNECTIVITY.md) と
[COMPATIBILITY.md](COMPATIBILITY.md)（英語）にあります。

## 使い方

```js
import init, {
  init_with_config, join_room_async, update_position, send_message,
  register_event_callback, get_version, get_build_info, MistEvent, Delivery,
} from "@tik-choco/mistlib";

await init();
console.log("MistLib", get_version(), JSON.parse(get_build_info()));

init_with_config("alice", JSON.stringify({
  signaling: {
    mode: "nostr_auto", // 既定値。ローカル relay を先に試し、つながらないときだけ他の relay へ
    nostr: {
      relays: ["wss://relay.example.com"],
      inviteSalt: "my-app-2026",     // salt と code が一致するピア同士が発見し合う
      inviteCode: "a-shared-secret", // 必ず自前の値を。組み込みの既定値はプレースホルダ
    },
  },
  aoiRange: 20.0,
}));

register_event_callback((eventType, fromId, payload, roomId) => {
  if (eventType === MistEvent.PeerConnected) console.log("peer joined:", fromId); // ピアが接続した
});

await join_room_async("lobby");
update_position(0.0, 1.5, 0.0);
send_message("", new TextEncoder().encode("hello"), Delivery.Reliable); // "" でブロードキャスト
```

アバターが動いたら `update_position` を呼ぶこと。これがトポロジーと AOI を駆動する。

## API

以下は主な関数。WASM の全 API はパッケージ同梱の `mistlib_wasm.d.ts`、
[基本 API](mistlib-wasm/src/ffi.rs)、[ストレージ API](mistlib-wasm/src/storage.rs) を参照。
C ABI の全体は [ネイティブの公開関数](mistlib-native/src/ffi.rs) を参照。

`send_message` の宛先を空にすると参加中の全ルームにブロードキャストする。WASM の
`get_neighbors()` は全ルームの近傍情報を統合する。対象を一つのルームに絞るときは `*_in_room` を使う。

### WASM (JavaScript)

| 関数 | 動作 |
| --- | --- |
| `init_with_config(id: string, config: string): boolean` | ノードを生成する。設定が不正なら `false` を返す |
| `set_config(data: string): boolean` / `get_config(): string` | 設定（JSON）の変更・取得 |
| `join_room(room_id: string): void` | ルームに参加する。別の ID で再度呼べば複数ルームに同時参加できる |
| `join_room_async(room_id: string): Promise<any>` | 同上。ルームが使える状態になってから resolve する |
| `leave_room(room_id?: string \| null): void` | 指定ルームから退出するか、進行中の参加を取り消す。どちらにも該当しなければ例外を投げる |
| `leave_room_async(room_id: string): Promise<any>` | 指定ルームから退出する。再参加する場合は後始末が完了するまで await する |
| `leave_all_rooms(): void` | 全ルームから退出し、参加処理中のものも取り消す |
| `update_position(x: number, y: number, z: number): void` | 参加中の全ルームへ自分の位置を報告する |
| `update_position_in_room(room_id: string, x: number, y: number, z: number): void` | 同上、指定ルームのみ。未参加なら例外を投げる |
| `send_message(target_id: string, data: Uint8Array, method: number): void` | 特定のピアへ、または `""` でブロードキャスト |
| `send_message_in_room(room_id: string, target_id: string, data: Uint8Array, method: number): void` | 指定ルーム経由で送信する。未参加なら例外を投げる |
| `get_neighbors(): string` / `get_all_nodes(): string` | 現在の見え方を JSON で取得 |
| `get_neighbors_in_room(room_id: string): string` / `get_all_nodes_in_room(room_id: string): string` | 指定ルームの近傍・ノード情報を JSON で取得。未参加なら例外を投げる |
| `set_node_identity(publicKey: Uint8Array, sign: Function): string` / `clear_node_identity(): void` | 参加前に呼び、返り値のノード ID に対応する Ed25519 の鍵を設定する。`sign(message)` は署名かその `Promise` を返す。ほかの参加者はこの ID を名乗れず、直接届いたメッセージは相手側で `senderAuth` が `1` になる |
| `node_id_for_public_key(publicKey: Uint8Array): string` | Ed25519 の公開鍵に対応するノード ID を返す |
| `register_event_callback(callback: Function): void` | ピア・AOI・ルームのイベントを `callback(eventType, fromId, payload, roomId, via, senderAuth)` で受け取る。`senderAuth` が `1` でない限り、`fromId` を許可の根拠に使わない |
| `storage_add(name: string, data: Uint8Array): Promise<string>` | 呼び出し時に `data` をコピーして保存し、コンテンツ ID（CID）で resolve する |
| `storage_add_owned(name: string, data: Uint8Array): Promise<string>` | 呼び出し時のコピーをせず、`data` の背後にあるバッファの所有権を受け取って保存する。下の注意を参照 |
| `storage_add_pinned_owned(name: string, data: Uint8Array): Promise<string>` | `storage_add_owned` と同じ。保存と同時に pin し、自動削除の対象から外す |
| `storage_get(root_cid: string): Promise<Uint8Array>` | CID で blob を取得する |
| `get_version(): string` / `get_build_info(): string` | リリース版と、ロードしたビルドを表す JSON |

通常は `storage_add` を使う。戻る前に `data` をコピーするので、バッファはすぐに再利用できる。
`_owned` 形式は、大きなデータでこの全体コピーを省くためのもの（Wasm メモリへのコピーは残る）。
同じバッファをほかで使っていないか確かめずに置き換えないこと。

- 受理時に、`data` が一部だけの view でも、背後の `ArrayBuffer` **全体**を同期的に切り離す。
  同じバッファを参照する view はすべて使えなくなるが、保存されるのは `data` の範囲だけ。
- 受理後は、書き込みが失敗しても所有権は戻らない。再試行するには、元データを読み直すか、
  自分でコピーを残しておく。
- バッファを転送できない場合（`SharedArrayBuffer`、切り離し済みのバッファ、転送に非対応の環境など）は、
  Promise が reject される。コピーにはフォールバックしない。

WASM で非推奨だが、この版でも動くもの:

| 関数 | 動作 | 代わりに使うもの |
| --- | --- | --- |
| 引数なしの `leave_room()` またはルーム ID が `null` / `undefined` | 全ルームから退出し、一度だけ警告を出す | `leave_all_rooms()` |
| `leave_room_id(room_id: string): void` | `leave_room(room_id)` の別名 | `leave_room(room_id)` |
| `leave_room_id_async(room_id: string): Promise<any>` | `leave_room_async(room_id)` の別名 | `leave_room_async(room_id)` |

### ネイティブ C ABI

文字列は UTF-8、バイナリは生のバイト列で渡す。どちらも `(ポインタ, バイト長)` の組を使い、
終端の NUL は不要。近傍やノードの情報はイベントから取得する。

| シンボル | 動作 |
| --- | --- |
| `bool init_with_config(const uint8_t* id_ptr, size_t id_len, const uint8_t* config_ptr, size_t config_len)` | ノードを生成する。設定が不正なら `false` を返す |
| `void set_config(const uint8_t* data, size_t len)` | 設定（JSON）を変更する |
| `void join_room(const uint8_t* room_ptr, size_t room_len)` | ルームに参加する |
| `void leave_room_id(const uint8_t* room_ptr, size_t room_len)` | 非推奨名。指定ルームから退出するか、進行中の参加を取り消す。該当するルームがなければ何もしない |
| `void leave_all_rooms(void)` | 全ルームから退出し、進行中の参加を取り消す |
| `void leave_room(void)` | 非推奨。`leave_all_rooms` と同じく**全ルーム**から退出する |
| `void update_position(float x, float y, float z)` | 参加中の全ルームへ自分の位置を報告する |
| `void update_position_in_room(const uint8_t* room_ptr, size_t room_len, float x, float y, float z)` | 同上、指定ルームのみ |
| `void send_message(const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | 特定のピアへ、または空の target でブロードキャスト |
| `void send_message_in_room(const uint8_t* room_ptr, size_t room_len, const uint8_t* target_ptr, size_t target_len, const uint8_t* data_ptr, size_t data_len, uint32_t method)` | 指定ルーム経由で送信する。未参加ならログに残して送らない |
| `void register_event_callback(EventCallback cb)` | `void cb(uint32_t type, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`。`NULL` を渡すと解除する（0.8.0-beta.7 以降）。戻った時点で旧コールバックは実行中でなく、以後呼ばれない |
| `void register_event_callback_v2(EventCallbackV2 cb)` | `void cb(uint32_t type, const uint8_t* room, size_t room_len, const uint8_t* from, size_t from_len, const uint8_t* data, size_t data_len)`。両方登録すると両方が呼ばれる。`NULL` で同じように解除する |
| `uint32_t storage_add(const uint8_t* name_ptr, size_t name_len, const uint8_t* data_ptr, size_t data_len, uint8_t* cid_buffer, size_t cid_buffer_len)` | blob を保存して CID を書き込む。CID の長さを返す。失敗時とバッファ不足時は `0` |
| `uint32_t storage_get(const uint8_t* cid_ptr, size_t cid_len, uint8_t* buffer, size_t buffer_len)` | blob を取得する。書き込んだバイト数、バッファ不足なら必要な長さ、失敗時は `0` を返す |
| `uint32_t get_config(uint8_t* buffer, size_t buffer_len)` | 設定の JSON を書き込む。その長さを返す。バッファ不足なら `0` |
| `uint32_t get_version(uint8_t* buffer, size_t buffer_len)` / `uint32_t get_build_info(uint8_t* buffer, size_t buffer_len)` | 版またはビルドの JSON を書き込む。バッファ不足ならコピーせず必要な長さを返す |

指定ルーム用のネイティブ `leave_room(const uint8_t*, size_t)` は将来のリリースで導入予定。
指定ルームからの退出には `leave_room_id`、全ルームからの退出には `leave_all_rooms` を使う。

`get_build_info()` は `version`、`commit`、`dirty`、`profile`、`target` を含む JSON 文字列を返す。
同じリリース版でも、基準になったコミットとローカル変更の有無を確認できる。

**配送モード** — 正常に継続している接続での、再送と順序の特性を表す。
`Delivery.Reliable`（`0`）は失われたデータを再送し、順序も保つ。
`Delivery.UnreliableOrdered`（`1`）は欠落しうるが順序は乱れない。
`Delivery.Unreliable`（`2`）は欠落・順序入れ替わりを許す代わりに遅延が最小。
`Delivery.ReliableUnordered`（`3`）は失われたデータを再送するが、順序は保証しない。対応 channel が利用できない場合は reliable ordered に fallback する。
イベント ID も同様に `MistEvent` から取れる。

どのモードも、切断や再接続をまたぐ到達は保証せず、相手アプリが処理を終えたことも示さない。
必要なら、メッセージ ID、ACK（受領確認）、再送、重複排除をアプリ層で設計する。

## 設定

`init_with_config`（または後から `set_config`）に渡す JSON オブジェクト。省略した項目は既定値の
まま。`get_config()` は現在有効な設定をそのまま吐き出すので、どのキーが何になっているかを
確かめるのが一番早い。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `signaling.mode` | `"nostr_auto"` | `"nostr_auto"` はループバックのリレーを先に試し、接続できなければ他のリレーを使う、`"nostr"` は全 relay に接続、`"websocket"` は WebSocket シグナリングを使用 |
| `signaling.nostr.relays` | *(空)* | ピア発見に使うリレー。空のままだと起動時にネットワーク越しにリレー一覧を取得しに行くので、経路を自分で握りたければ明示すること |
| `signaling.nostr.inviteSalt` / `inviteCode` | プレースホルダ | 発見範囲をアプリ単位に区切る共有秘密。プレースホルダは公開値なので、そのままではループバックのリレーにしか接続しません。自前の値を設定し、`inviteCode` には長いランダム値を使ってください |
| `aoiRange` | `10.0` | 「近い」とみなす半径（ワールド単位） |
| `maxConnectionCount` | `30` | 同時接続数の上限 |
| `hopCount` | `2` | メッセージ中継の最大ホップ数 |
| `maxMessageBytes` | `65536` | 1 メッセージあたりの拒否閾値 |
| `storageMaxCapacityMb` | `8192` | コンテンツアドレス指定ストレージのローカル上限 |
| `iceServers` | 公開 STUN 3本 | WebRTC の ICE サーバ。TURN を足すならここを差し替える |

### ピアが直接接続できないとき

既定の `iceServers` には公開 STUN サーバーが 3 台含まれ、TURN サーバーは含まれません。STUN はピアの直接接続を支援します。モバイル回線、キャリアグレード NAT（CGNAT）、ファイアウォールなどで直接接続できない場合は、TURN サーバーが通信を中継します。

1. 両方のピアが同じ招待コードで同じルームに参加していることを確認します。同じピアを別のネットワークで試し、そこで接続できてもテザリングや社内ネットワークでは待機が続く場合は、TURN を試します。
2. 両方のピアで、`init_with_config` に渡す JSON に例の `iceServers` 配列を追加します。既定の一覧を置き換えるため、引き続き使う STUN サーバーも含めます。TURN の URL、`username`、`credential` は、両方のピアから到達できる TURN サーバーの値に置き換えます。UDP が遮断されている場合は、`turns:turn.example.com:443` のように、サーバーが提供する TCP または TLS の接続先を使います。プロキシが必須のネットワークでは、ネイティブのピアに `HTTPS_PROXY` も設定します。ネイティブのピアでこの 2 つを使うには、0.8.0-beta.10 以降が必要です。詳しくは [Networks that block UDP or require a proxy](CONNECTIVITY.md#networks-that-block-udp-or-require-a-proxy) を参照してください。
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

複数のブラウザアプリが mistlib で状態を P2P 共有している — [TC Space](https://tik-choco.github.io/tc-space/)、[TC Town](https://tik-choco.github.io/tc-town/)、[TC Chat](https://tik-choco.github.io/tc-chat/)、[TC Storage](https://tik-choco.github.io/tc-storage/) ほか。一覧は [TC Home](https://tik-choco.github.io/tc-home/) から。

## ステータス

開発途上であり、API はまだ安定していない。リリースにはタグを打っているが、wire プロトコルは
リリース間で変わりうる。

## ライセンス

[Mozilla Public License 2.0](LICENSE)
