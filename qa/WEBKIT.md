# WebKit / Safari の検証方針

TC アプリは iPhone / iPad の Safari 利用者も対象にしている。配布品質ゲートの必須ブラウザは
Chromium と Firefox で、WebKit は **記録だけ（advisory）** の段階にある。このファイルは
(1) 現在の扱い、(2) 必須に上げる条件、(3) 実機 Safari の確認手順を定める。

## 1. 現在の扱い（記録のみ）

- `qa/policy.json` の `browsers` が必須（`chromium`, `firefox`）、`advisoryBrowsers` が記録のみ（`webkit`）。
  同じブラウザを両方に入れることはゲートが拒否する。
- `.github/workflows/quality.yml` の `browser` ジョブは WebKit を `continue-on-error` の別 leg で実行し、
  必須と同じ suite（delivery、aoi、multi-room、leave-rejoin、relay-outage、peer-restart、storage、
  storage-wan、soak、mixed-room）を同じ項目で動かす。証跡は `evidence-browser-webkit`。
- `qa/gate.py` は記録のみのブラウザのレポートが **無い・失敗・古い・壊れている** 場合もゲートを
  不合格にしない。代わりに受領書の `advisory` と実行サマリー（`$GITHUB_STEP_SUMMARY`）へ
  `passed` / `passed-with-exclusions` / `failed` / `invalid` / `missing` と項目ごとの内訳を出す。
  `qa/verify.py` は `advisory` を公開の判断に使わない（必須の証跡だけを再導出して照合する）。
- 必須ブラウザの基準は変えない。必須のレポートで `notApplicable` を使うとゲートは不合格にする。

### 対象外の記録

実行前に `qa/capabilities.mjs` のプローブで `RTCPeerConnection`/`RTCDataChannel` と、
OPFS（`navigator.storage.getDirectory` と `FileSystemFileHandle.createWritable`。WASM の
ブロックストアが必要とする）の有無を調べる。無い API に依存する項目は黙って飛ばさず、
レポートの case に `notApplicable: true` と `reason`（理由）を残す（`passed` は `false` のまま）。

- WebRTC が無い: 全項目が対象外
- 書き込み可能な OPFS が無い: `storage` / `storage-wan` / `mixed-room` が対象外
- 理由の無い対象外は「失敗」として数える。API があるのに失敗した項目は対象外にせず失敗として記録する

プローブ結果は `report.capabilities` に入る。

### Linux を選んだ理由

WebKit は Linux（`ubuntu-latest` の Playwright WebKit）で動かす。ブラウザの suite は Linux の native
ライブラリと組み合わせ、netem による WAN 整形（`MISTLIB_QA_NETEM`）と、ゲートの「ブラウザのレポートは
Linux で実行」という契約をそのまま使えるため、既存のジョブに 1 leg 足すだけで済む。
ただし Linux の Playwright WebKit は iOS の Safari と同一ではない（WebRTC・OPFS の実装差がありうる）。
Linux で対象外が多く残り、実機との差が大きいと分かった場合は macOS runner（macOS の native
ライブラリと組み合わせ、ゲートのプラットフォーム契約も広げる）へ移す。その判断は下の条件 2 に含める。

## 2. 必須に上げる条件

次をすべて満たしたら、`webkit` を `advisoryBrowsers` から `browsers` へ移す変更を単独のコミットで出す。

1. develop の品質ゲートで、WebKit の leg が **連続 10 回**、全項目で `passed`（`failed` 0、`notRunCases` 0、
   `invalid` / `missing` 無し）。再試行で成功した回は数えない。10 回は 2 週間以上にまたがること。
2. その 10 回の `notApplicable` が 0。Linux で対象外が残るなら、macOS runner に移して同じ条件を再度満たす。
   対象外のまま必須にはできない（必須レポートは `notApplicable` を拒否する）。
3. 失敗の原因を実装と実行環境に切り分けてあり、環境依存の不安定さが残る項目が無い。
   Linux の WebKit と実機 Safari の結果が食い違う場合は、実機側を優先して原因を記録する。
4. 下の実機チェックリストを iPhone と iPad の少なくとも各 1 台で完了し、結果を凍結ドキュメント
   （日付付き）に残す。
5. 公開リポジトリの CI / Release に置いた `quality.yml`（オーバーレイ）と同期済み。

昇格の変更で行うこと: `qa/policy.json` を更新、`qa/test_gate.py` の `test_webkit_is_record_only_in_policy`
と `qa/capabilities.test.mjs` の方針テストを更新、`quality.yml` の webkit の `advisory` / `continue-on-error`
を外す、`docs/publish/PUBLISHING.md` と `tests/README.md` を更新する。
昇格の後に基準を緩めてはならない。

## 3. 実機の Safari（iPhone / iPad）の確認手順

CI では実機の Safari の挙動（バックグラウンドの扱い、ITP、容量制限）は検証できない。
リリース候補ごと、および WebKit に関わる変更の後に、次を実機で確認する。実機の確認結果は
（日付、機種、iOS / iPadOS のバージョン、候補のバージョン、各項目の結果）を記録する。
自動 QA の結果には含めず、公開の承認にもまだ使わない。

### 準備

- 対象: iPhone と iPad それぞれの最新の iOS / iPadOS、および 1 世代前（可能なら）。
  通常のタブ（Safari）と、ホーム画面に追加した PWA の両方。プライベートブラウズは別項目で確認する。
- 配布物の npm パッケージ（または公開した WASM アーカイブ）を使うホストページを、HTTPS で配信する
  （ローカルの検証では `localhost` 以外の HTTP だと WebRTC やストレージの挙動が変わる）。
- 相手は別の端末（PC の Chromium など）を 1 台用意し、同じルームに入れる。
- Mac があれば Safari の「Web インスペクタ」で実機のコンソールとネットワークを取る。

### チェックリスト

接続
- [ ] ページを開き、ルームへ参加して相手と接続できる（接続までの時間が通常の目安内）
- [ ] 双方向にメッセージが届き、順序と内容が正しい
- [ ] Wi-Fi とモバイル回線のそれぞれで接続できる（NAT 越えの失敗を記録）
- [ ] 2 つ目のルームへ参加し、ルーム間でメッセージが漏れない

再接続
- [ ] 機内モードを数秒入れて戻すと自動で復帰する（または復帰しない場合の挙動が明確）
- [ ] Wi-Fi ↔ モバイルの切り替え後に復帰する
- [ ] ルームから退出して再参加を繰り返しても接続できる（3 回以上）
- [ ] 相手側のプロセスを落として再起動したとき、再接続できる

バックグラウンドからの復帰
- [ ] 別のアプリへ切り替えて 10 秒 / 1 分 / 5 分後に戻る。接続状態とメッセージ送受信を確認
- [ ] 画面ロック後に復帰する
- [ ] タブを切り替えて戻る（非表示タブのタイマー抑制の影響を記録）
- [ ] 復帰できなかった場合、アプリが切断を検知して再接続の導線を出す

ストレージの保持
- [ ] コンテンツを保存し、ページを再読み込みしても保持される（CID で取得できる）
- [ ] Safari を完全に終了して再起動した後も保持される
- [ ] 大きめのデータ（例: 数 MiB から数十 MiB）を相手から取得し、サイズと内容が一致する
- [ ] ストレージ API が使えない状況（プライベートブラウズ、容量不足）で、エラーが分かる形で出る

ITP と保存容量の制限
- [ ] Safari の ITP は、ユーザーが一定期間サイトを操作しないと、そのオリジンのスクリプトから書ける
  ストレージ（OPFS・IndexedDB・localStorage など）を削除することがある。数日〜1 週間以上
  放置した後に開き、保存済みデータが消えていたときにアプリが復旧できるか確認する
  （ホーム画面に追加した PWA は ITP の対象外になることがある。通常タブと挙動を分けて記録）
- [ ] `navigator.storage.estimate()` で使用量と上限を確認し、上限に近づいた場合の挙動
  （書き込みの失敗が握りつぶされず、利用者に伝わる）を確認する
- [ ] `navigator.storage.persist()` の結果（許可されるか）を記録する
- [ ] ページを開いたままメモリ圧迫でタブが破棄・再読み込みされた場合に、状態が壊れず復帰する
- [ ] プライベートブラウズでは、保存が保持されない前提で利用者への案内が出る

### 結果の扱い

- 失敗した項目は、再現手順・端末・OS のバージョン・コンソールのログを添えて issue にする。
- 自動 QA で再現できる失敗は、`qa/suite.mjs` の項目か単体テストに落とす。
- 実機の確認は、ここに書いた条件 4 を満たす根拠の一部になる。単独では公開の承認を作らない。
