# RUvnc Web クライアント設計

作成日 2026-12-11

状態 設計案

## 1. 目的と範囲

Android 端末の Chrome から RUvnc Server に接続する、WebAssembly 製の PWA クライアントを作る。既存の `ruvnc.exe` とは別の成果物とし、RFB の解析とデコードは Rust のコードを共有する。

初版は画面表示、タッチとキーボードによる操作、VNC 認証、PWA としてのインストールを対象とする。クリップボード、画質の切り替え、複数ディスプレイと仮想デスクトップの切り替えはその次に対応する。音声、H.264 (GPU モード)、ファイル転送は後続検討とする。

## 2. 接続経路

Android 端末では、事前に ConnectBot でサーバー PC への SSH トンネルを作る。現行は ConnectBot と AVNC (互換モードに接続) の組み合わせで運用しており、Web クライアントは AVNC を ruVNC PWA に置き換える想定とする。ConnectBot のポート転送に web リスナー用の 1 本 (例 `5800 → 127.0.0.1:5800`) を加える。暗号化と相手の確認は SSH が受け持ち、トンネル内は平文の RFB と VNC 認証を使う。これは既存の互換モードを「SSH トンネル内で利用」する方針と同じである。

```
Android                                     Windows (ruvnc-server)
┌──────────────────────────┐   SSH -L      ┌───────────────────────────────┐
│ Chrome PWA               │  5800→        │ web リスナー 127.0.0.1:5800    │
│  http://127.0.0.1:5800/  │══════════════▶│  ├ GET /…  → PWA の静的配信    │
│  ├ UI（タッチ・キー入力）  │               │  └ GET /ws → WebSocket         │
│  └ Worker: WASM + WS     │               │      ↓ ローカルの対で橋渡し     │
│     + OffscreenCanvas    │               │    既存の RFB サーバー処理      │
└──────────────────────────┘               └───────────────────────────────┘
ConnectBot のポート転送で 5800 → 127.0.0.1:5800 を設定する
```

- ブラウザは TCP に直接つなげないため、サーバーに WebSocket を受ける web リスナーを追加する。RUvnc モードの TLS (相互認証と ALPN による振り分け) はブラウザから扱えないので、Web クライアントでは使わない。
- PWA の静的ファイルも同じ web リスナーからトンネル経由で配信する。配信元が `http://127.0.0.1:<port>` になり、ブラウザは安全なコンテキストとして扱う。そのため Service Worker とインストールが使え、公開ホスティングと証明書は不要になる。公開サイトから localhost へつなぐ場合に Chrome が出すローカルネットワークの許可確認も起きない。
- 配信元はポートごとに別扱いになる。インストールした PWA と保存した接続設定を保つため、ConnectBot 側のローカルポートは固定にする。
- web リスナーは既定で loopback だけで待ち受ける。WebSocket の開始要求では Origin と Host の一致を確かめ、端末内の別サイトからの接続を拒否する。VNC 認証は省略できない。
- WebSocket から既存の RFB サーバー処理への橋渡しには、`session` で TLS をブロッキング RFB に渡している、ローカルの接続の対を使う方式を流用する。RFB サーバー本体は変えない。
- Android は SSH アプリをバックグラウンドで止めることがある。ConnectBot の常駐通知を有効にし、電池の最適化の対象から外す運用を README に記載する。

## 3. 共有する Rust コード

既存の `src/rfb/client.rs` は `TcpStream`、ブロッキングの `Read`、`std::time::Instant` と `thread::sleep` に依存する。`wasm32-unknown-unknown` ではこれらが使えないため、そのままは載らない。一方、コーデック (Tight、ZRLE、Raw)、ピクセル形式、DES による VNC 認証は純 Rust で、flate2 (zlib-rs)、jpeg-decoder、des はどれも WASM でビルドできる。

そこで、OS、ネットワーク、時刻に依存しない部分を `crates/rfb-core` に切り出し、exe と Web クライアントの両方から使う。サーバー用のエンコーダーは feature `server` で分け、Web クライアントのビルドには含めない。

## 4. Web クライアントの構成

### 受信処理

WASM ではブロッキングで受信を待てない。受信したバイトは次の 2 段で処理する。

1. 枠取り (状態を持たない先読み): ヘッダーだけを見て、1 矩形分のバイトがそろったかを判定する。Tight は圧縮長、ZRLE は長さの接頭辞、Raw は矩形の大きさからバイト数が分かる。
2. デコード (状態を持つ): そろった矩形だけを既存の `Decoder` に渡す。

zlib の状態は巻き戻せないため、途中まで読んで足りなければやり直す方式は使わない。

### スレッドと描画

- Dedicated Worker が WebSocket、WASM、OffscreenCanvas を持つ。更新のあった矩形だけを `putImageData` で描く。
- メインスレッドは UI と入力だけを受け持ち、`postMessage` で Worker に渡す。

### 入力

- タッチは次のように割り当てる。タップは左クリック、長押しは右クリック、2 本指のドラッグはホイール、ピンチは手元での拡大とする。トラックパッド風の操作モードも用意する。
- キー入力は隠した input 要素で `beforeinput` と `compositionend` を拾う。日本語 IME で確定した文字は Unicode keysym (`0x0100_0000 | コードポイント`) で送る。サーバーはこの形式にすでに対応している。
- Ctrl、Alt、Win、Esc、Tab、F キー、Ctrl+Alt+Del はツールバーに置く。
- クリップボードは拡張クリップボード (UTF-8) でやり取りし、相手が対応していなければ Latin-1 の従来形式で送る。プロトコルの処理は exe と同じ `rfb-core::clipboard` を使う。手元への書き込みはページにフォーカスがあれば自動で行い、できなければメニューのボタンで行う。手元からの送信は、ブラウザの制約上ボタン操作で `navigator.clipboard.readText` を呼ぶ。安全なコンテキスト (HTTPS か localhost) でないページでは使えず、許可されないこともあるため、そのときは入力欄を開いて貼り付けてもらう。
- 「Paste」は、テキストの送信に続けて同じ Worker の処理で Ctrl+V を送る。サーバーはクリップボードへの反映を待ってからキーを処理する。送信できなかったときは、古い内容を貼り付けないよう Ctrl+V も送らない。
- 音声入力は IME の機能を使う。認識の途中で文字が何度も書き換わるため、隠した input 要素ではなく見える入力欄で受け、利用者が確定してから Unicode keysym で送る。

### 画質と適応制御

exe のクライアントと同じ回線の推定 (`rfb-core::pace`) を使う。WASM では時刻を取れないため、Worker が `performance.now()` を受信のたびに渡す。更新の先頭と同じかたまりで届いたバイトは届くまでの時間が分からないので、推定には使わない。回線に収まる間隔まで次の差分要求を送らずに待ち、送ってよい時刻は Worker のタイマーで `tick` を呼んで知らせる。サーバーが要求を 1 件ずつ数える拡張 (`REQUEST_WINDOW`) に応えたら、exe のクライアントと同じ条件で差分要求を 2 件まで先行させる。

### 複数ディスプレイと仮想デスクトップ

- 仮想デスクトップは exe と同じ疑似エンコーディングで一覧を受け取り、Ctrl+Win+←/→ を送って切り替える。
- 複数ディスプレイは、サーバーが `--display` で表示するディスプレイを決め、クライアントから切り替えるプロトコルを持たない。Web クライアントでも対象外とする。

### 接続設定

接続設定は配信元ごとのストレージに保存する。パスワードは既定では保存しない。

### 再接続

スマートフォンのブラウザは、裏に回ったページの通信を止める。ページ側からは防げないため、切れた後につなぎ直す。

- 通信が途切れたときは最後の画面を残し、ページが表示されている間に再接続する。間隔を空けて 7 回まで試し、つながらなければ接続画面に戻る。裏にある間は試さず、表示に戻ったときに始める。
- 表示に戻ったときに接続が残っていれば、画面全体を要求する。5 秒以内に何も届かなければ、切れたものとして扱う。
- パスワードはページのメモリーだけに持ち、切断したときと再接続を断念したときに捨てる。OS がページごと破棄した場合は入力し直す。
- 認証の失敗とプロトコルのエラーでは再接続しない。

## 5. ソース配置

```
Cargo.toml                 [workspace] members = [".", "crates/rfb-core", "web"]
crates/rfb-core/           OS・ネットワーク・時刻に依存しない RFB の中核
  src/lib.rs               Rect、読み取り補助、上限値
  src/pixel.rs             ピクセル形式
  src/codec/               Tight、ZRLE、Raw (エンコーダーは feature "server")
  src/auth.rs              DES による VNC 認証
  src/clipboard.rs         拡張クリップボード (UTF-8) と従来形式
  src/desktops.rs          仮想デスクトップの一覧
  src/pace.rs              回線の推定、更新の間隔、画質の自動調整 (時刻は呼び出し側が渡す)
  src/session.rs           ブロッキングしないクライアントの状態機械と、矩形がそろったかの判定
src/                       既存の exe。rfb-core を使う
  web.rs                   HTTP 静的配信、WebSocket (RFC 6455)、RFB への橋渡し
  server/mod.rs            --web-port / --web-root の解釈と待ち受けの起動
web/                       crate ruvnc-web (cdylib)
  src/lib.rs               JS に公開する C の関数 (wasm-bindgen は使わない)
  www/                     index.html、app.js (画面・タッチ・キー入力と keysym 変換)、
                           worker.js (WebSocket・WASM・描画)、style.css、
                           manifest.webmanifest、sw.js、icons/
scripts/build-web.ps1      WASM をビルドして web/dist を作る
```

- WebSocket は自前で実装する。開始時の応答に使う SHA-1 は ring の `SHA1_FOR_LEGACY_USE_ONLY` を使い、依存を増やさない。
- 静的ファイルは exe に埋め込まず、設定したフォルダーから配信する。既定は exe と同じ場所の `web/` とし、exe のビルドが WASM のビルドに依存しないようにする。
- サーバー設定には `web_port` (省略時は無効) と `web_root` を追加する。web リスナーは `listen` の値によらず 127.0.0.1 だけで待ち受け、TLS の有無にかかわらず互換モードの RFB を橋渡しする。

## 6. 実装手順

1. `crates/rfb-core` を切り出す。動作は変えず、`cargo test --locked` と `cargo clippy --locked --all-targets` が通ること、rfb-core が `wasm32-unknown-unknown` でビルドできることを確認する。
2. サーバーに web リスナー (WebSocket と静的配信) を追加する。開始時のやり取りと WebSocket の枠の処理を単体テストで確認する。
3. WASM クライアントの最小版を作る。対象は接続と VNC 認証、Tight / ZRLE / Raw / CopyRect / Cursor / DesktopSize、タッチ入力とキー入力、PWA としてのインストールとする。
4. クリップボード、画質と適応制御、仮想デスクトップの切り替えを追加する。複数ディスプレイの切り替えはサーバー側にプロトコルがないため対象外とした。
5. 後続検討: 音声 (WS の別経路と WebCodecs の Opus、AudioWorklet)、H.264 (WebCodecs の VideoDecoder)、ファイル転送。

## 7. 懸念点

- jpeg-decoder を SIMD なしで WASM に載せると、Android では重い可能性がある。遅い場合は Worker の ImageDecoder でデコードする方式に切り替える。
- ConnectBot がバックグラウンドで止まると接続が切れる。表示に戻ったときに自動でつなぎ直すが、トンネルが止まったままの場合は SSH アプリを開き直す必要がある。
