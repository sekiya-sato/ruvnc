# ruVNC

**音も、ファイルも、更新も、ひとつの EXE で。** ruVNC は、サーバーとクライアントを Rust で一から書いた Windows 向けのリモートデスクトップです。離れた PC の画面を手元に映し、キーボードとマウスで操作できます。ruVNC 同士なら、画面と一緒にシステム音声も届き、ファイルは Ctrl+C / Ctrl+V やドラッグ＆ドロップでやり取りでき、サーバーの更新まで手元から済ませられます。Claude や Codex に接続先の操作を任せることもできます (MCP)。

既存の UltraVNC とも双方向につながるので、今の環境を残したまま乗り換えられます。

**注意! この ruVNC は MIT LICENSE ではありません**  [英語ライセンス](LICENSE)   [日本語訳](LICENSE_ja)

## ruVNC のメリット

### 動画を音付きで、口元まで合わせて見られる

- 接続先の Windows のシステム音声を、Opus で圧縮して手元で再生します。回線が揺れると受け取る量を自動で増やし、落ち着くと戻すので、途切れにくさと遅れの少なさを両立します。
- **映像遅延**で動画の音ずれを合わせられます。自動では音声のバッファ量に合わせ、Bluetooth イヤホン向けの自動 (小・中・大) ではイヤホン内の遅れも見込んで足します。100～800 ms を 50 ms 刻みで固定もできます。「再生中のみ」にすると、接続先で動画などを再生している間だけ遅らせ、普段の操作は遅れません。受け取った画面はすぐ復号し、表示だけを遅らせるので、回線の推定や画質の調整は乱れません。
- 手元の Bluetooth イヤホンのボタンで、接続先の再生アプリを再生・一時停止・曲送りできます。曲名やジャケット画像も手元の Windows のメディア表示に出ます。

[音声と映像遅延](docs/readme_detail.md#ruvnc-相互-tls-モード)

### 遅い回線や SSH のトンネル越しでも見やすい

- 受信速度から回線を推定し、JPEG 画質と更新の回数を自動で下げます。動画のように変わり続ける画面でも、途中の画面を送らずに間隔をそろえて滑らかに見せ、帯域の約 25% を音声と操作に残します。
- 色数の少ない領域はパレットで、写真のような領域は JPEG で送り分けます。
- 対応する PC では GPU で H.264 に圧縮・復号できます (試験機能)。
- 拡大表示でも文字の輪郭がぼやけにくい描き方をします。

[インターネット経由で使う](docs/readme_detail.md#インターネット経由-ssh-のポート転送-で使う) · [GPU 画面転送](docs/readme_detail.md#gpu-画面転送)

### ファイルはいつもの Ctrl+C / Ctrl+V で

- **ファイル転送モード**を On にすると、エクスプローラーと同じ操作で接続先とファイルやフォルダーをやり取りできます。
- **ドラッグ＆ドロップ**にも両方向で対応します (0.8.11 以降)。手元のファイルをビューアーへ落とせば接続先へ、接続先のファイルをつかんだままビューアーの外へ出せば手元へコピーします。
- 小さいファイルがたくさんあっても、1 件ごとの応答を待たずに続けて送るので、遅延の大きい回線でも待たされにくくなっています (双方が 0.8.11 以降のとき)。
- メニューの **File** からは、送信先や受信先を選んでまとめて転送できます。更新日時もそのまま残します。
- 大きい転送は、回線の速さから見込んだ時間を示してから始めます。ファイル転送モードでは、転送先の空き容量が足りなければ始めません。

[ファイル転送モード](docs/readme_detail.md#ファイル転送モード-ctrlc--ctrlv) · [接続情報とファイル転送](docs/readme_detail.md#接続情報とファイル転送)

### 証明書で守られた接続

- 相互 TLS でサーバーとクライアントの証明書を互いに確かめ、暗号化した接続の中でさらに VNC パスワードを確認します。証明書のない相手は、パスワードを試す前に断ります。
- 画面、音声、ファイル転送、サーバー更新の通信は、すべてこの TLS の中を通ります。

[TLS 証明書の発行と設定](docs/TLS証明書の発行と設定.md)

### サーバーの保守を手元で済ませられる

- **サーバーの遠隔更新**: クライアントから新版を送ると、サーバーが Ed25519 の署名と版番号を確かめてから差し替えます。新版が起動できなければ旧版に戻し、入力済みのパスワードも引き継ぎます。
- **Windows サービス**として登録すれば、Windows の起動直後から待ち受け、UAC の確認画面も接続元から操作できます。Ctrl+Alt+Del も送れます。
- **Wake-on-LAN**: 接続先に MAC アドレスを書いておくと、選択画面に **WOL** ボタンが出て、同じ LAN にあるスリープ中や電源オフの PC を起こせます (1.0.0 以降)。

[サーバー更新と署名](docs/readme_detail.md#サーバー更新と署名) · [Windows サービス](docs/readme_detail.md#windows-サービスとしてインストールする) · [Wake-on-LAN](docs/readme_detail.md#wake-on-lan-で起こしてから接続する-wake_mac)

### 迷わない操作

- ツールバーはアイコンで並び、マウスを乗せると説明が出ます。状態表示やファイル転送のダイアログを開いている間も、画面は止まりません。
- **最前面に固定**を On にすると、手元の別のアプリを操作している間も接続先の画面を見続けられます。
- 接続先の**仮想デスクトップ**を一覧から選んで切り替えられます。
- クリップボードのテキストは UTF-8 で共有し、日本語もそのまま通ります。
- Scroll Lock を On にすると、Win キーや Alt+Tab も接続先へ送れます。

[メニュー](docs/readme_detail.md#メニュー) · [仮想デスクトップ](docs/readme_detail.md#仮想デスクトップの切り替え) · [クリップボード共有](docs/readme_detail.md#クリップボード共有)

### Claude や Codex から操作できる (MCP、0.9.0 以降)

- `ruvnc mcp` は MCP サーバーとして動き、起動中のビューアーを通して AI が接続先の画面を見て操作します。`ruvnc.json` の接続名を指定するだけです。
- AI が操作できるのは、ツールバーの **AI 操作** を On にした接続だけです。Off にすれば途中の操作も止まります。`ruvnc.json` にない接続先へつなぐときは、毎回 ruVNC が承認を求めます。
- 続く操作を 1 回にまとめて送り、結果の画面まで受け取れるので、AI とのやり取りの回数が減ります。
- 手元のクライアントだけの機能なので、サーバーの更新は要りません。UltraVNC サーバーにも使えます。

[AI から操作する](docs/readme_detail.md#ai-から操作する-ruvnc-mcp)

### スマートフォンからも

Android の Chrome と iPhone の Safari から **Web クライアント (PWA)** で接続できます (両方で接続を確認済み)。タッチとトラックパッドの 2 通りの操作、ソフトウェアキーボード、クリップボード、仮想デスクトップの切り替え、画質の自動調整に対応し、ホーム画面に追加してアプリのように起動できます。

[Android と iPhone から Web クライアントで使う](docs/readme_detail.md#android-と-iphone-から-web-クライアントで使う---web-port)

### UltraVNC とそのままつながる

UltraVNC の Server と Viewer とは、VNC パスワードを使う互換モードで双方向に接続できます。ruVNC 同士の機能が要らない相手とは、今までどおりつなげます。

[UltraVNC 互換モード](docs/readme_detail.md#ultravnc-互換モード)

### Brynhildr 2 にもつながる (0.10.0 以降)

接続先に `"protocol": "brynhildr"` を指定すると、Windows のクライアントから Brynhildr 2 のサーバー (パブリックモード) の画面を表示し、マウスとキーボードで操作できます。通信は暗号化されないため、信頼できる LAN か VPN の中で使ってください。

[Brynhildr 2 に接続する](docs/readme_detail.md#brynhildr-2-に接続する-protocol)

## 接続モードと使える機能

| 機能 | UltraVNC 互換モード | ruVNC 相互 TLS モード | Brynhildr 2 |
| --- | --- | --- | --- |
| 画面表示・キーボード・マウス | ○ | ○ | ○ |
| クリップボード (テキスト) | ○ (相手が Extended Clipboard 対応なら UTF-8) | ○ | — |
| 仮想デスクトップの切り替え | ○ (キー操作で切り替え) | ○ (ruVNC 0.8.0 以降は一覧から選べる) | ○ (キー操作で切り替え) |
| 通信の暗号化と証明書の確認 | — | ○ | — |
| システム音声・映像遅延・メディア操作 | — | ○ | — |
| ファイル転送・ファイル転送モード | — | ○ (ドラッグ＆ドロップは ruVNC 0.8.11 以降) | — |
| サーバーの遠隔更新 | — | ○ | — |
| AI からの操作 (MCP) | ○ | ○ | ○ (クリップボードと日本語の入力は不可) |

Wake-on-LAN は接続前に送るため、どの接続モードでも使えます。

## すぐに試す

Windows では同じ `ruvnc.exe` を `server` と `client` の引数で切り替えます。証明書を用意したうえで、次のように起動します (アドレスは例です)。

```powershell
.\ruvnc.exe server --listen 0.0.0.0 --port 5901 --tls-ca ca.pem --tls-cert server.pem --tls-key server-key.pem --enable-audio --enable-file-transfer
```

```powershell
.\ruvnc.exe client 192.0.2.10::5901 --tls-ca ca.pem --tls-cert client.pem --tls-key client-key.pem --audio --video-delay auto
```

Claude Code から操作するには、次のように登録し、ビューアーの **AI 操作** を On にします (Codex の登録方法は[利用ガイド](docs/readme_detail.md#ai-から操作する-ruvnc-mcp)にあります)。

```powershell
claude mcp add --scope user --transport stdio ruvnc -- C:\ruvnc\ruvnc.exe mcp
```

設定は、EXE と同じフォルダーの `ruvnc.json` にまとめて書けます。接続先を複数登録すると、起動時の選択画面で選べます。`wake_mac` に接続先 PC の MAC アドレスを書くと、その行に WOL ボタンが出ます。

映像遅延、最前面に固定、ウィンドウの位置、ファイル転送のフォルダーなど、画面で変えた設定は接続先ごとに `%USERPROFILE%\.ruvnc\client-state.json` へ保存し、次の接続で使います。詳しくは[利用ガイド](docs/readme_detail.md#ビューアーが覚える設定)を参照してください。

```json
{
  "client": {
    "connections": [
      {
        "name": "自宅 PC",
        "target": "192.0.2.10::5901",
        "wake_mac": "AA:BB:CC:DD:EE:FF",
        "audio": true,
        "tls": {
          "ca": "ca.pem",
          "cert": "client.pem",
          "key": "client-key.pem"
        }
      },
      {
        "name": "会議室 PC (Brynhildr)",
        "protocol": "brynhildr",
        "target": "192.0.2.20:55500",
        "wake_mac": "AA-BB-CC-DD-EE-01"
      }
    ]
  }
}
```

MAC アドレスは、接続先 PC の PowerShell で `Get-NetAdapter` を実行すると `MacAddress` 列で確認できます。

セットアップ、JSON 設定、起動引数、ビルドの手順は [ruVNC 利用ガイド](docs/readme_detail.md)を参照してください。

## 動作環境

| OS | サーバー | クライアント |
| --- | --- | --- |
| Windows 11 x64 | 対応 | 対応 (すべての機能) |
| Linux・macOS | — | 画面表示とキーボード・マウス操作に対応 |
| Android (Chrome) | — | Web クライアント (PWA) に対応。音声とファイル転送は不可 |
| iPhone (Safari) | — | Web クライアント (PWA) に対応。音声とファイル転送は不可 |

[ビルド手順](docs/readme_detail.md#ビルド) · [JSON 設定](docs/readme_detail.md#json-設定ファイル) · [起動引数](docs/readme_detail.md#起動引数)

## ライセンス

Copyright © 2026 Sekiya Sato. All rights reserved. [LICENSE](LICENSE)

法令または GitHub の利用規約により認められる範囲を除き、
ruVNC の利用、複製、改変、再配布には、著作権者の事前の書面による許諾が必要です。

第三者のコードやライブラリには、それぞれのライセンスが適用されます。
