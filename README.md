# ruVNC

ruVNC は、サーバーとクライアントの両方を全面的に Rust で書き直した、VNC方式のリモートデスクトップです。離れた PC の画面を表示し、キーボードとマウスで操作できます。

セットアップ、JSON 設定、起動引数、ビルドの手順は [ruVNC 利用ガイド](docs/readme_detail.md)を参照してください。

**注意! このruVNCは、MIT LICENSEではありません**  [英語ライセンス](LICENSE)   [日本語訳](LICENSE_ja)

## 主な特徴

標準 VNC に加えて、ruVNC 同士の相互 TLS 接続では次の機能を利用できます。

- **音声再生** — 接続先の Windows のシステム音声を手元の Windows クライアントで再生します。対応する再生アプリは Bluetooth イヤホンなどから操作でき、曲名やジャケット画像も手元に表示されます。動画の音ずれは、ツールバーの映像遅延 (自動、Bluetooth イヤホン向けの自動、または 100～800 ms を 50 ms 刻み) で合わせられます。 [音声の設定](docs/readme_detail.md#ruvnc-相互-tls-モード)
- **サーバーの遠隔更新** — クライアントから新版を送り、サーバーが Ed25519 署名とバージョンを確認してから差し替えます。新版が待ち受けを開始できない場合は旧版に戻します。 [サーバー更新と署名](docs/readme_detail.md#サーバー更新と署名)
- **GPU による画面転送（試験機能）** — 対応する Windows PC で、サーバーは GPU で画面を H.264 に圧縮し、クライアントは GPU で復号・表示します。 [GPU 画面転送](docs/readme_detail.md#gpu-画面転送)
- **ファイル転送** — メニューからファイルやフォルダーを更新日時ごと送受信できます。ファイル転送モードでは、エクスプローラーと同じ Ctrl+C / Ctrl+V で接続先とファイルをやり取りできます。 [ファイル転送モード](docs/readme_detail.md#ファイル転送モード-ctrlc--ctrlv)
- **Wake-on-LAN** — スリープ中や電源オフの接続先を起こしてから接続します。SSH のポート転送で別の LAN にある PC も、ゲートウェイでコマンドを実行して起こせます。 [Wake-on-LAN の設定](docs/readme_detail.md#wake-on-lan-で起こしてから接続する-wake_macwake_command)
- **認証の強化** — 相互 TLS でサーバーとクライアントの証明書を検証し、暗号化した接続内で VNC パスワードも確認します。 [TLS 証明書の発行と設定](docs/TLS証明書の発行と設定.md)

Windows クライアントのメニューはアイコンで並び、マウスを乗せると説明が出ます。接続先の**仮想デスクトップ**も一覧から選んで切り替えられます。 [メニューと仮想デスクトップ](docs/readme_detail.md#メニュー)

Android 端末の Chrome と iPhone の Safari からは **Web クライアント (PWA)** で接続できます (両方で接続を確認済み)。SSH のポート転送 (Android は ConnectBot など) を通して、タッチ操作やソフトウェアキーボード、クリップボードと仮想デスクトップの切り替えに対応します。ホーム画面に追加してアプリのように起動できます。 [Android と iPhone から Web クライアントで使う](docs/readme_detail.md#android-と-iphone-から-web-クライアントで使う---web-port)

既存の UltraVNC サーバーやビューアーとは、VNC パスワードを使う互換モードで双方向に接続できます。 [UltraVNC 互換モード](docs/readme_detail.md#ultravnc-互換モード)

## 動作環境

| OS | サーバー | クライアント |
| --- | --- | --- |
| Windows 11 x64 | 対応 | 対応 |
| Linux・macOS | — | 画面表示とキーボード・マウス操作に対応 |
| Android (Chrome) | — | Web クライアント (PWA) に対応。音声とファイル転送は不可 |
| iPhone (Safari) | — | Web クライアント (PWA) に対応。音声とファイル転送は不可 |

Windows では同じ `ruvnc.exe` を `server` と `client` の引数で切り替えます。 [ビルド手順](docs/readme_detail.md#ビルド) · [JSON 設定](docs/readme_detail.md#json-設定ファイル) · [起動引数](docs/readme_detail.md#起動引数)

## ライセンス

Copyright © 2026 Sekiya Sato. All rights reserved. [LICENSE](LICENSE)

法令または GitHub の利用規約により認められる範囲を除き、
ruVNC の利用、複製、改変、再配布には、著作権者の事前の書面による許諾が必要です。

第三者のコードやライブラリには、それぞれのライセンスが適用されます。
