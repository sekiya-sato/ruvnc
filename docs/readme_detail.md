# ruVNC 利用ガイド

[概要に戻る](../README.md)

Rust 製のリモートデスクトップです。Windows 11 x64 では共通の `ruvnc.exe` を `server` と `client` の引数で切り替えます。Linux・macOS ではクライアントを利用できます。

- Windows の主ディスプレイを DXGI で取得し、画面、キーボード、マウスを転送します。既定ポートは TCP 5900 です。
- UltraVNC 互換モードは RFB と VNC パスワードを使用します。ruVNC の相互 TLS モードではシステム音声と署名付きサーバー更新を利用できます。
- クライアントのメニューから Win、Alt+Tab などを送ったり、接続先の仮想デスクトップを切り替えたりできます。Scroll Lock を有効にすると Win キー (Win+Shift+S などの組み合わせを含む)、Alt+Tab、Print Screen などの特殊キーも手元で処理せず接続先へ送ります。
- 主ディスプレイを既定で転送し、サーバーの --display で転送する画面を選べます。複数画面を1枚に合成する機能と、仮想ディスプレイドライバーの配備は後続項目です。

## ビルド

### Windows

Visual Studio の C++ ビルドツールと Rust の Windows MSVC 環境で実行します。

```powershell
cargo build --release --locked
cargo test --locked
.\target\release\ruvnc.exe --version
```

### Linux・macOS

各 OS の Rust 環境でビルドします。Linux のビューアーは X11 または Wayland のセッションで起動します。macOS では Xcode Command Line Tools が必要です。

```sh
cargo build --release --locked
./target/release/ruvnc client SERVER_HOST:0
```

通常の VNC と相互 TLS で接続でき、画面表示、キーボード・マウス、`--view-only`、`--snapshot` に対応します。Linux・macOS のビューアーでは音声、クリップボード共有、ファイル転送メニューを利用できません。接続先プロファイルが複数ある場合は起動引数で接続先を指定します。

### コンソールの扱い

Windows の `ruvnc.exe` は GUI アプリとしてビルドしているため、ダブルクリックしてもコンソールは開きません。エラーはメッセージボックスで表示します。

- PowerShell などから実行すると、呼び出し元のコンソールに出力します。終了を待たずにプロンプトが戻るため、出力はプロンプトの後に表示されます。
- 前面のサーバーなどで終了まで待たせる場合は、`.\ruvnc.exe server | Out-Host` のようにパイプでつなぎます。停止は Ctrl+C です。
- サーバーをダブルクリックで起動した場合 (`ruvnc.json` が `server` だけのとき) は、ログを表示するコンソールを開きます。
- VNC パスワードの入力は、クライアント・サーバーともダイアログで行います。

### ローカルリリース

`Cargo.toml` の `version` を上げて `cargo update -p ruvnc --offline` で `Cargo.lock` を更新し、コミットしてから実行します。

```powershell
.\scripts\release-local.ps1
```

テスト、リリースビルド、版番号の確認、`data\update-private.pk8` による更新署名と検証を行います。その後、`ruvnc.exe`、`ruvnc.exe.sig`、`update-public.bin` を `target\release-deploy` にコピーします。既存の EXE は `ruvnc.exe.prev` に退避し、`ruvnc.json` と証明書には触れません。`target\deploy-service-5901` の `client` と `server`、`target\commonclient` の EXE も更新します。配布先は `-Destination` または環境変数 `RUVNC_RELEASE_DESTINATION` で変えられます。`-SkipTests`、`-AllowDirty`、`-NoDeployFolder` で各手順を省略できます。配布先の `ruvnc.exe` が起動中の場合は、終了するよう表示して中止します。

配布先で起動中の ruVNC は、ビルドと署名検証が済んでから停止します。配布先の署名を確認後、同じ引数で再起動します。0.7.0 以降は接続先の選択画面から接続した場合も、選んだ接続先に再接続します。パスワードの入力が必要な設定では再起動後も入力を求めます。再起動時の作業ディレクトリは配布先です。

## JSON 設定ファイル

EXE と同じフォルダーに UTF-8 の `ruvnc.json` を置くと、`client` と `server` が該当する設定を読み込みます。引数なしで EXE を起動すると `client` があれば接続し、`server` だけならサーバーを起動します。両方あればクライアントが優先です。どちらの設定もなければ使い方を表示します。明示した `client`、`server` や起動オプションは JSON より優先されます。設定ファイル内の相対パスは EXE のフォルダーが基準です。CLI で渡す相対パスは実行時の作業フォルダーが基準です。項目を省略すると既定値が適用されます。未定義の項目 (新しい版の項目やメモなど) は無視し、`ruvnc.json: ignored unknown setting client.connections[0].項目名` のように場所だけをログに書きます (値は書きません)。クライアントは `log_file` を指定していればそのファイルに、サーバーはサービスなら `service.log` に記録します。既存の項目で型が違う場合や JSON の構文が誤っている場合は、行・列を表示して終了します。

### クライアントの例

```json
{
  "client": {
    "target": "192.0.2.10::5901",
    "password": "****",
    "encoding": "auto",
    "audio": true,
    "transfer_warn_mb": 1024,
    "tls": {
      "ca": "ca.pem",
      "cert": "client.pem",
      "key": "client-key.pem"
    }
  }
}
```

`target` は `host`、`host:display`、`host::port` の形式で、既定は `127.0.0.1` です。`encoding` は `auto`、`raw`、`zrle`、`tight`、`quality` は 0～9 の整数で既定は 6、`lossless` は真偽値です。同時指定時は `lossless: true` が優先されます。`quality` を指定しない場合は、UltraVNC の自動モードと同様に受信速度から回線を推定し、20 Mbit/s 未満では JPEG 画質を下げます (8 Mbit/s 以上は 5、3 Mbit/s 以上は 3、それ未満は 1)。推定が 50 Mbit/s 未満の回線では、更新 1 回の平均サイズと回線の推定から、回線の約 75% に収まる更新回数 (60～1 回/s の段階) を選び、一定の間隔で更新を要求します。動画などで画面が変わり続けても途中の画面は送らずに間引き、間隔をそろえて滑らかに見せます。残りの約 25% は音声と操作用に空けます。更新が大きくなると回数はすぐ下げ、余裕のある状態が 1 秒続いたら上げます。`quality` を指定したうえで回線に合わせて下げたい場合は `adaptive_quality: true` とします (`quality` が上限)。`adaptive_quality: false` で自動調整を止めます。`min_quality` は自動調整で下げる下限 (0～9、既定 1) です。推定値、更新の上限、現在の画質はメニューの状態表示で確認できます。状態表示の「受信」はサーバーから届いた更新の数、「表示」は実際に描いた回数で、メニューやダイアログを開いていた時間は計測から除きます。`audio`、`view_only`、`stats` は真偽値で既定は `false` です。`stats` を有効にすると、2 秒ごとに更新数・描画数・受信速度・回線の推定・更新の上限 (`pace`)・JPEG 画質をログに書きます。`log_file` はログの追記先のパスです。ダブルクリックやショートカットで起動したクライアントはコンソールを持たず、ログが残らないため、音声の途切れ (`Audio: buffer ran dry`) や画質・更新回数の変化 (`Screen: link about …`) を調べるときに指定します。`clipboard` は真偽値で既定は `true` (クリップボード共有を有効にして接続) です。`audio_port` は番号で、音声有効時の既定は画面と同じポートです。`update_signature` は EXE の更新署名ファイルのパスです。`transfer_warn_mb` は、ファイル転送を始める前に大きさを確かめる目安 (MiB、既定 1024) です。`wake_mac`、`wake_broadcast`、`wake_command`、`wake_wait` は [Wake-on-LAN](#wake-on-lan-で起こしてから接続する-wake_macwake_command) の設定です。

### 接続先を複数登録する例

`client.connections` に接続先を並べます。各項目の `target` は必須で、`name` は選択画面の表示名です。既存のクライアント設定は接続先ごとに指定できます。

```json
{
  "client": {
    "connections": [
      {
        "name": "通常の VNC",
        "target": "192.0.2.10::5900"
      },
      {
        "name": "ruVNC / TLS",
        "target": "192.0.2.10::5901",
        "audio": true,
        "tls": {
          "ca": "ca.pem",
          "cert": "client.pem",
          "key": "client-key.pem"
        }
      }
    ]
  }
}
```

1件だけなら自動で接続し、複数件なら接続先の選択画面を開きます。従来どおり `client.target` で1件を指定する書き方も使えます。`client 192.0.2.10::5900` のように CLI から接続先を指定すると、選択画面を省略し、一致する登録先の設定を使います。先頭で示した従来形式の設定と `connections` は同じ `client` に併記せず、使う形式を選んでください。

### 複数のサーバーでクライアント証明書を共通にする例

`client` の直下に `tls` を書くと、すべての接続先で同じ CA とクライアント証明書を使います。接続先ごとの `tls` に書いた項目は共通設定より優先されます。共通の `tls` はすべての接続先に適用されるため、TLS を使わない接続先 (通常の VNC) と併用する場合は、接続先ごとに `tls` を書いてください。

次の例は、192.0.2.10 と 192.0.2.20 の両方でサーバーを起動し、別の PC から SSH のポートフォワードで接続する構成です。音声・更新・ファイル転送も画面と同じポートを通るため、サーバーごとにトンネルを1本張れば足ります。

```powershell
ssh -N -L 15901:192.0.2.10:5901 -L 15902:192.0.2.20:5901 踏み台ホスト
```

```json
{
  "client": {
    "tls": {
      "ca": "ca.pem",
      "cert": "client.pem",
      "key": "client-key.pem"
    },
    "connections": [
      { "name": "サーバー A (SSH)", "target": "127.0.0.1::15901", "audio": true },
      { "name": "サーバー B (SSH)", "target": "127.0.0.1::15902", "audio": true }
    ]
  }
}
```

トンネル経由では、ローカルポートでサーバーを切り替えます。相互 TLS ではどちらのサーバーも設定した CA を使って検証します。

### サーバーの例

```json
{
  "server": {
    "listen": "0.0.0.0",
    "port": 5901,
    "password": "****",
    "enable_audio": true,
    "enable_file_transfer": false,
    "uac": true,
    "tls": {
      "ca": "ca.pem",
      "cert": "server.pem",
      "key": "server-key.pem"
    },
    "update_key": "update-public.bin",
    "web_port": 5800
  }
}
```

`listen` は IP アドレスで既定は `127.0.0.1`、`port` は待受ポート番号で既定は 5900 です。`display` は Windows の画面番号で、省略時は主画面です。`view_only`、`test_pattern`、`allow_sas`、`prevent_sleep`、`enable_audio`、`enable_file_transfer` は真偽値で既定は `false` です。`uac` も真偽値で、省略時は `--service` で登録するときだけ有効になります。`audio_port` は音声用ポート番号、`update_key` は更新用公開鍵のパスです。`web_port` は Web クライアント用のポート番号で、省略時は無効です。`web_root` は Web クライアントのファイルを置いたフォルダーで、省略時は EXE と同じ場所の `web` です (後述の「Android から Web クライアントで使う」)。

`uac` を `true` にすると、接続元から UAC の確認画面を操作できます (後述の「UAC の確認画面を接続元から操作する」)。管理者として実行する必要があります。`enable_file_transfer` と同時に有効にでき、その場合のファイル操作はログオン中の利用者の権限で行います。この例は UAC 操作を有効にした構成で、`ruvnc.exe server --service` だけでサービスとして登録できます。

両モードの `tls` は `ca`、`cert`、`key` のパスを指定します。TLS を使う場合は3つすべて指定します。`password` は省略可能な文字列です。例の `****` を設定する VNC パスワードに置き換えます。入力を省略してファイルの値で認証するには、接続するクライアントとサーバーで同じ値を使います。`--password` を指定した場合はその値が優先されます。両方を省略した場合、クライアントは `RUVNC_PASSWORD` を確認し、設定がなければ入力ダイアログを表示します。`password` を書くとファイルに平文で保存されます。

同じ設定については CLI が優先されます。旧設定の `allow_client` と `--allow-client` は互換性のため読み取ります。クライアント証明書の認証には設定した CA を使います。JSON で有効にした項目は `--no-audio`、`--no-view-only`、クライアントの `--no-stats`、`--no-clipboard`、サーバーの `--no-test-pattern`、`--no-sas`、`--no-prevent-sleep`、`--no-file-transfer`、`--no-uac` で無効にできます。たとえば、設定を使ってサーバー更新だけ実行する場合は `.\ruvnc.exe client --no-audio --update-server` とします。

Windows サービスでは `server --service` で登録した時点の設定を保存します。その後 JSON の値をサービスに反映するには、サービスを削除してから再登録します。

## 起動引数

### UltraVNC 互換モード

```powershell
.\ruvnc.exe server --listen 0.0.0.0 --port 5901
.\ruvnc.exe client 192.0.2.10::5901
```

サーバーは `--password PASSWORD` で VNC パスワードを受け取ります。省略すると起動時に入力ダイアログを表示します。パスワードは印字可能な ASCII 1～8 文字です。クライアントも `--password PASSWORD` を指定でき、省略時は `RUVNC_PASSWORD` または入力ダイアログを使います。UltraVNC Viewer でも `192.0.2.10::5901` を使えます。このモードでは画面・入力を暗号化しないため、信頼できるネットワーク内で使ってください。

### ruVNC 相互 TLS モード

両端に同じ CA の公開証明書と、それぞれの証明書・秘密鍵を配置します。相互 TLS で双方の証明書チェーン、有効期限、用途、秘密鍵の所持を検証し、続いて TLS 内で VNC パスワードを確認します。接続先の IP や DNS 名は TCP 接続だけに使います。 [TLS 証明書の発行と設定](TLS証明書の発行と設定.md)

```powershell
.\ruvnc.exe server --listen 0.0.0.0 --port 5901 --tls-ca ca.pem --tls-cert server.pem --tls-key server-key.pem --enable-audio --update-key update-public.bin
.\ruvnc.exe client 192.0.2.10::5901 --tls-ca ca.pem --tls-cert client.pem --tls-key client-key.pem --audio
```

音声は双方で有効にした場合に、サーバーの既定の音声出力を WASAPI で取得して Opus で転送します。クライアントは 100 ms ためてから再生を始め、途切れるたびに 40 ms ずつ (最大 400 ms) ためる量を増やします。30 秒途切れなければ 20 ms ずつ戻します。既定では画面と同じ TCP ポートへの別接続を使います。別ポートを使う場合は、先のコマンドに双方とも `--audio-port 5902` を加えます。

Windows 版のサーバーとクライアントがともに 0.7.6 以降の場合は、クライアントに接続した Bluetooth イヤホンなどから、サーバーで Windows のメディアコントロールに登録されている再生アプリを操作できます。再生・一時停止・停止・次の曲・前の曲のうち、再生アプリが対応する操作を使えます。サーバーまたはクライアントを閲覧専用にすると音声の受信だけが有効です。別のアプリがクライアント側の操作先になっている場合は、Windows のメディアコントロールで ruVNC を選択してください。サーバー 0.7.7 以降を `--uac` (サービス登録の既定) で動かしている場合は、画面にログオンしている利用者の権限で子プロセス (`ruvnc.exe media-worker`) を起動して再生アプリを操作します。音声の取得は SYSTEM 権限のまま行い、利用者がサインインしていない間はメディア操作だけが無効になります。

サーバーとクライアントがともに 0.7.9 以降の場合は、サーバーで再生中の曲名・アーティスト名・ジャケット画像を、クライアントの Windows のメディア表示（音量表示やロック画面など）に表示します。ブラウザーで再生している YouTube などでは、動画のタイトル・チャンネル名・サムネイルが表示されます。曲が変わったときだけ送信し、256 KiB を超える画像は送信しません。曲の情報を公開していない再生アプリでは「ruVNC」と表示します。

`client` で主に使うオプションは `--view-only`、`--encoding auto|raw|zrle|tight`、`--lossless`、`--adaptive-quality`、`--no-adaptive-quality`、`--min-quality N`、`--stats`、`--log-file FILE`、`--no-clipboard`、`--wake MAC` です。ポート指定は `host::port`、VNC のディスプレイ番号指定は `host:display` です。

### メニュー

Windows クライアントのウィンドウ上部のメニューはアイコンで並びます。マウスを乗せると説明が出ます。閲覧専用 (`--view-only`) ではキー操作と仮想デスクトップの項目を出しません。

| アイコン | 項目 | 動作 |
|---|---|---|
| 鍵 | Ctrl+Alt+Del | Ctrl+Alt+Del を送る ([Ctrl+Alt+Del を送る](#ctrlaltdel-を送る---allow-sas)) |
| 4 つの四角 | Win | Win キーを送る (スタート メニュー) |
| 左右の矢印 | Alt+Tab | Alt+Tab を送る |
| モニター | Win+D | Win+D を送る (デスクトップの表示) |
| 3 本線 | Ctrl+Esc | Ctrl+Esc を送る |
| 重なった四角 | 仮想デスクトップ | 下記の[仮想デスクトップの切り替え](#仮想デスクトップの切り替え) |
| 回る矢印 | 再表示 | 画面全体を受け取り直す |
| 虫眼鏡と倍率 | 原寸表示 | 原寸表示とウィンドウに合わせた表示を切り替える。On の間は色付き |
| クリップボード | クリップボード共有 | 共有の On/Off。On の間は色付き、Off の間は薄く表示 |
| 重なった書類 | ファイル転送モード | 下記の[ファイル転送モード](#ファイル転送モード-ctrlc--ctrlv)の On/Off。ファイル転送を使えるときだけ表示 |
| 戻る矢印 | サーバ更新 | 相互 TLS で更新署名があるときだけ表示 |
| 波形 | Status | 接続状態 |
| フォルダー | File | ファイル転送 |
| i | About | 版の情報 |

アイコンは Windows のアイコン フォント (Windows 11 は Segoe Fluent Icons、Windows 10 は Segoe MDL2 Assets) で描きます。

### 仮想デスクトップの切り替え

メニューの仮想デスクトップのアイコンを選ぶと、次の項目が出ます。

- **接続先の仮想デスクトップの一覧** — 今のデスクトップに印が付きます。選ぶと、そのデスクトップまで Ctrl+Win+←/→ を送って移ります。サーバーが ruVNC 0.8.0 以降のときだけ出ます。
- **前のデスクトップ** / **次のデスクトップ** — Ctrl+Win+←/→ を送ります。
- **タスク ビュー** — Win+Tab を送り、接続先の画面でデスクトップを選べます。

サーバーが 0.8.0 以降なら、仮想デスクトップが 2 つ以上あるときだけアイコンを出し、デスクトップを増やしたり減らしたりすると接続中でも出し入れします。一覧はサーバーの Explorer がレジストリに保存する値 (`HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops`) から読み、0.5 秒ごとに確かめます。サービス (`--uac`) では画面にログオンしている利用者の値を読みます。

0.8.0 より前の ruVNC サーバーや UltraVNC サーバーは一覧を送らないため、常にアイコンを出し、**前のデスクトップ**、**次のデスクトップ**、**タスク ビュー** で切り替えます。キー操作として送るので、相互 TLS は不要です。

### クリップボード共有

ビューアーとサーバーの間で、クリップボードのテキストを自動で共有します。相手が Extended Clipboard (UltraVNC、TigerVNC など) に対応していれば UTF-8 で送るので日本語もそのまま通ります。対応していない相手とは従来の Latin-1 で送るため、Latin-1 にない文字は `?` になります。扱うのはテキストだけで、1 MiB を超えるテキストは送らず、受け取っても捨てます (接続は切りません)。

ビューアーのメニューのクリップボード共有のアイコンで、接続中でも共有を止めたり再開したりできます。接続した時点ではどちらのクリップボードも上書きせず、接続後に次にコピーしたテキストから送ります。メニューで Off から On に戻したときは、その時点の手元のテキストを送ります。`--no-clipboard` (JSON では `"clipboard": false`) を指定すると共有を止めた状態で接続します。ビューアーの `--view-only` では受信だけ、サーバーの `--view-only` ではビューアーから届いたテキストを受け付けません。

### 接続情報とファイル転送

接続するとタイトルに `ruVNC (sv サーバーの版 cl クライアントの版) 接続先` の形で表示します（例: `ruVNC (sv 0.8.5 cl 0.8.4) 自宅 PC (SSH 転送)`）。接続先は `client.connections` で選んだ場合はその `name`、`name` がない場合や `target` だけの設定では `target` をそのまま表示します。**About** でも確認できます。版を通知しない旧版や他社サーバーでは、サーバー欄を「取得不可」と表示します。**Status** には接続先・ポート・解像度・直近のエンコード・表示 FPS・受信速度・RFB 送受信量が表示されます。

**File** を使うには、双方で ruVNC 0.3.0 以降を使って相互 TLS で接続し、サーバーの起動引数に `--enable-file-transfer` を加えます。サーバーの実行ユーザー (`--uac` のときは画面にログオンしている利用者) がアクセスできるドライブ、割り当て済みネットワークドライブ、フォルダーを参照し、ファイルを双方に転送できます。閲覧専用では転送できません。

- **ファイルをサーバーへ送信**: 送信先のフォルダーを選び、送るファイルを選びます (複数選択可)。
- **フォルダーをサーバーへ送信**: 送信先のフォルダーを選び、送るフォルダーを選びます。中のサブフォルダーとファイルもまとめて送ります。サーバーが ruVNC 0.7.3 以降である必要があります。
- **サーバーから受信**: サーバー側のファイルを押すと選択・解除します。**このフォルダーごと選択** でフォルダーも選べます。1 ファイルだけなら保存先のファイル名を、複数なら受信先のフォルダーを選びます。

転送の前に転送先を調べ、件数と合計の大きさを示します。同じ名前のファイルがあれば **上書きする** か **同じ名前のファイルはスキップする** かを選べます。サーバーへの上書きには、サーバーが ruVNC 0.7.3 以降である必要があります。同じ名前のフォルダーとファイルがぶつかるもの、シンボリックリンクは転送しません。転送中はタイトルに進み具合 (`[転送中 45%]`) を出し、終わると転送・上書き・スキップした件数を表示します。

合計が `transfer_warn_mb` (既定 1024 MiB) 以上のときは、回線の推定速度から見込んだ時間を添えて、始める前に確かめます。双方が 0.8.6 以降なら、ファイルの更新日時も送り、転送先のファイルに同じ日時を付けます。フォルダーの日時は転送した時刻になります。

### ファイル転送モード (Ctrl+C / Ctrl+V)

メニューの **ファイル転送モード** を On にした間だけ、Ctrl+C と Ctrl+V でファイルを接続先とやり取りできます。Off の間は、これまでどおり Ctrl+C と Ctrl+V はそれぞれの PC の中で働きます。**File** と同じく相互 TLS とサーバーの `--enable-file-transfer` が必要で、サーバーが 0.8.6 以降のときだけ On にできます。

- **接続先から手元へ**: 接続先のエクスプローラーでファイルやフォルダーを選んで Ctrl+C を押すと、手元の一時フォルダーへ受け取り、手元のクリップボードに入れます。受け取り終わるとタイトルに知らせが出るので、手元のエクスプローラーなどで Ctrl+V を押して貼り付けます。
- **手元から接続先へ**: 手元のエクスプローラーでファイルをコピーし、ビューアーで Ctrl+V を押すと、接続先の一時フォルダーへ送り、接続先のクリップボードに入れてから Ctrl+V を送ります。接続先で、そのとき選ばれている場所に貼り付きます。手元のクリップボードがテキストのときは、通常の Ctrl+V として送ります。

合計が `transfer_warn_mb` 以上のとき、または転送できないものがあるときは、始める前に確かめます。転送先の空き容量が足りなければ転送しません。Ctrl+X もコピーとして扱い、元のファイルは消しません。前の転送が終わるまでは、次のコピーや貼り付けは受け付けません。

一時フォルダーは、それぞれの PC の利用者の一時フォルダー (`%TEMP%\ruVNC-clip`) に作ります。貼り付けがいつ終わるか分からないため、使っている間は消さず、ビューアーやサーバーを次に起動したときに消します。同時に開いているほかのビューアーの分は消しません。一時フォルダーを経由するため、転送する大きさの分だけ、一時フォルダーと貼り付け先の両方の容量を使います。ロック画面など、利用者がサインインしていない間は使えません。

サーバーの `--display 1` や `--display 2` で、Windows が割り当てた `DISPLAY1` や `DISPLAY2` を選べます。クライアントのウィンドウは手元の任意の画面へ移動できます。

接続時は、接続先の画面を縦横比を保ったまま Windows の作業領域に収めます。メニューの **原寸表示** のアイコン (虫眼鏡) の隣には、原寸に対する今の表示倍率 (例: `62%`) を表示します。選ぶと原寸表示 On (100%、アイコンは色付き) に変わり、接続先の1ピクセルを手元の1ピクセルで表示し、見切れる部分はスクロールバーで移動できます。もう一度選ぶとウィンドウに合わせて表示します。

ウィンドウに合わせて 1.2 倍以上に拡大するとき (最大化したときなど) は、接続先の画素をいったん 2〜3 倍にそのまま広げてから縮小して表示します。標準の補間だけで拡大するよりも、文字の輪郭がぼやけにくくなります。接続先の解像度は変えません。

キー入力などをしても画面が更新されないときは、メニューの **再表示** を選びます。差分ではなく接続先の画面全体を受け取り直し、ウィンドウ全体を描き直します。

### Windows サービスとしてインストールする

サーバー PC の `%ProgramFiles%\ruVNC` に `ruvnc.exe`、`ruvnc.json`、`ca.pem`、`server.pem`、`server-key.pem`、`update-public.bin` を配置します。起動に指定する証明書・鍵は EXE と同じフォルダーに置きます。サーバー秘密鍵の読み取りは管理者、SYSTEM、実際にサーバーを使う Windows ユーザーに限定してください。既存の手動起動サーバーを終了し、管理者 PowerShell で実行します。

別のフォルダー (例: `target\release-deploy`) の `ruvnc.exe` から管理者として `server --service` を実行すると、その EXE と設定が参照する証明書・鍵 (`tls`、`update_key`) を `%ProgramFiles%\ruVNC` にコピーしてから登録します。`ruvnc.json` はコピーしません (サービスの設定は登録時の値を保護フォルダーに保存します)。インストール先に内容の異なる同名ファイルがある場合は、上書きしてよいか確認します。登録済みのサービスが動いていて EXE を上書きできない場合は、先に `--service-uninstall` で削除してください。

```powershell
Set-Location (Join-Path $env:ProgramFiles 'ruVNC')
.\ruvnc.exe server --service
Get-Service ruVNC
```

`ruvnc.json` を置かない場合は、設定を引数で指定します。次の例は UAC 操作を有効にした登録です。

```powershell
.\ruvnc.exe server --service --uac --enable-file-transfer --listen 0.0.0.0 --port 5901 --tls-ca ca.pem --tls-cert server.pem --tls-key server-key.pem --enable-audio --update-key update-public.bin
```

引数と `ruvnc.json` のどちらにも `listen` と `port` がないと、既定の `127.0.0.1:5900` で登録されます。この場合、他の PC からは接続できず、同じ PC の UltraVNC など 5900 を使うサーバーとも重なります。登録後は `service.log` で待受アドレスを確認してください。

パスワードは初回登録時に入力します。サービスは Windows 起動時に開始します。既定では UltraVNC と同じく、SYSTEM 権限のワーカーがコンソールセッションで待ち受けます (`uac` が有効な状態)。利用者の権限で動くプロセスは、PC が省電力の待機 (モダンスタンバイ) に入ると Windows に一時停止されて接続を受けられなくなるためです。ファイル転送は、画面にログオンしている利用者の権限で行います。`--no-uac` を付けるか `ruvnc.json` の `uac` を `false` にして登録すると、従来どおりユーザーがコンソールにログオンしてからそのユーザー権限で待ち受けます。0.6.12 以前に登録したサービスに反映するには、`--service-uninstall` で削除してから登録し直します。

サービスはワーカーの開始・終了コード・エラー出力を `%ProgramFiles%\ruVNC\service-config\service.log` に記録します。このフォルダーは SYSTEM と管理者だけが読めます。待ち受けているかは管理者 PowerShell で確認します。

```powershell
Get-Content "$env:ProgramFiles\ruVNC\service-config\service.log" -Tail 5
```

`TLS RFB listening on 0.0.0.0:5901` と出ても他の PC から接続できない場合は、Windows ファイアウォールで受信を許可します。SYSTEM 権限のサービスには許可を求めるダイアログが出ません。

```powershell
New-NetFirewallRule -DisplayName "ruVNC" -Direction Inbound -Program "$env:ProgramFiles\ruVNC\ruvnc.exe" -Protocol TCP -LocalPort 5901 -Action Allow -Profile Private,Domain
```

サービス運用中の **サーバ更新** では、サービスが署名を独立に検証してから EXE を差し替え、待受を確認します。待受を確認できないときは旧版に戻します。

削除する場合は、管理者 PowerShell で同じフォルダーから実行します。

```powershell
.\ruvnc.exe server --service-uninstall
```

Windows サービス登録とサービスの起動設定、ログを削除します。EXE と証明書はフォルダーに残ります。設定を変えて登録し直す場合は、先にこのコマンドで削除します。

### UAC の確認画面を接続元から操作する (`--uac`)

通常のサーバーでは、接続先に UAC の確認画面が出ると画面取得と入力が拒否されます。`--uac` を付けると、RustDesk と同じ方式で LocalSystem の補助プロセスがコンソールセッションの画面取得と入力を担当します。UAC 表示中は描画をいったん止め、確認画面 (Winlogon デスクトップ) に切り替えて描画を再開します。「はい」「いいえ」のどちらでも、閉じると通常画面へ戻り、再接続は不要です。

管理者の許可は次のどちらかの形で与えます。

- **管理者コンソールで待ち受ける**: その画面を開いている間だけ有効です。Enter または Ctrl+C で終了すると、一時サービス `ruVNC-UAC` の登録を削除します。コンソールを閉じた場合も、補助プロセスは自動で停止します。

  ```powershell
  .\ruvnc.exe server --uac --listen 0.0.0.0 --port 5901 --tls-ca ca.pem --tls-cert server.pem --tls-key server-key.pem
  ```

- **Windows サービスとしてインストールする**: `--service` で登録すると既定で有効です (`--no-uac` で無効)。サービスはワーカーを SYSTEM 権限でコンソールセッションに起動します。Windows 起動後、ログオン画面の段階から待ち受けます。

`--uac` のワーカーは SYSTEM 権限で動作しますが、`--enable-file-transfer` と併用できます。ファイル転送のたびに、画面にログオンしている利用者の権限で子プロセス (`ruvnc.exe file-worker`) を起動し、ファイルの参照と読み書きはその子プロセスが行います。SYSTEM 権限でファイルを読み書きすることはありません。ログオン画面など利用者がサインインしていない間は、ファイル転送は失敗します。サービスとして登録した場合は、署名付きの遠隔更新 (**サーバ更新**) を引き続き使えます。管理者コンソールでの待受は、遠隔更新 (`--update-key`) に対応していません。管理者コンソールでの待受では、補助プロセスの実行ファイルと設定が `%ProgramFiles%\ruVNC-UAC` に置かれます。設定とログは SYSTEM と管理者だけが読めます。

接続後は、接続先の画面で管理者 PowerShell などを起動すると、UAC の確認画面が手元のウィンドウに表示されます。確認画面への切り替えの間、画面は一瞬止まります。ロック画面やログオン画面での操作は未確認です。

### 省電力の待機中でも接続できるようにする (`--prevent-sleep`)

PC がスリープに入るとネットワークも止まるため、クライアントから接続できません。サーバーの起動引数に `--prevent-sleep` を付けるか、`ruvnc.json` の `prevent_sleep` を `true` にすると、待ち受けている間は PC が自動でスリープに入らなくなります。モニターの消灯は止めません。既定ではオフで、Windows の電源設定どおりにスリープします。サービスで使う場合は、`--service` と一緒に指定して登録します。

Windows サービスとして登録したサーバーは、既定で SYSTEM 権限のワーカーが待ち受けるため、モダンスタンバイの PC ではこのオプションがなくても待機中に接続できます (UltraVNC と同じ)。モニターが消えているだけなら、どの起動方法でも接続できます。接続時にモニターを点灯させ、画面を取り込めるようになるまで最大 8 秒待ちます。すでにスリープしている PC には、このオプションを付けても接続できません。スリープ中や電源オフの PC は、次の Wake-on-LAN で起こしてから接続できます。

### Wake-on-LAN で起こしてから接続する (`wake_mac`、`wake_command`)

クライアントの接続設定に `wake_mac` (接続先 PC の有線 LAN の MAC アドレス) を書くと、接続の前に Wake-on-LAN のマジックパケット (UDP ポート 9) を送り、接続先が応答するまで 3 秒ごとに接続し直します。待っている間は 15 秒ごとにパケットを送り直し、`wake_wait` 秒 (既定 90、1～600) で諦めます。接続を拒否された、応答がない、受け付けた直後に切られた、といった起動途中の失敗だけを再試行し、パスワードや証明書の誤りはすぐにエラーにします。起きている PC に送っても影響はありません。

```json
{
  "client": {
    "connections": [
      {
        "name": "自宅 PC (同じ LAN)",
        "target": "192.0.2.10::5901",
        "wake_mac": "AA:BB:CC:DD:EE:FF",
        "wake_broadcast": "192.0.2.255"
      },
      {
        "name": "自宅 PC (SSH 転送)",
        "target": "127.0.0.1::15901",
        "wake_command": ["ssh", "user@gateway.example", "wakeonlan", "AA:BB:CC:DD:EE:FF"],
        "wake_wait": 120
      }
    ]
  }
}
```

- `wake_mac` は `AA:BB:CC:DD:EE:FF`、`AA-BB-CC-DD-EE-FF`、`AABBCCDDEEFF` のいずれかで書きます。接続先 PC で `Get-NetAdapter` を実行すると `MacAddress` 列で確認できます。
- `wake_broadcast` はパケットの宛先です。省略時は `255.255.255.255` です。複数のネットワークにつながったクライアントでは、接続先の LAN のブロードキャストアドレス (例: `192.0.2.255`) を指定してください。
- マジックパケットはルーターを越えず、SSH のポート転送 (TCP のみ) も通りません。SSH 転送などで別の LAN にある PC を起こす場合は、`wake_command` に、接続先と同じ LAN で常に動いている機器でパケットを送るコマンドを、プログラムと引数の配列で書きます。コマンドはコンソールを開かずに 1 回だけ実行し、30 秒で打ち切ります。パスワードの入力を求めるコマンドは使えないため、SSH は鍵で認証してください。`wake_mac` と併用できます。
- CLI では `--wake MAC` で `wake_mac` を指定し、`--no-wake` で JSON の `wake_mac` と `wake_command` を無効にします。
- 待っている間の経過は、PowerShell などから起動した場合にコンソールへ表示します。ダブルクリックで起動した場合は、接続するか諦めるまで画面に何も出ません。

接続先 PC 側では、次の設定が必要です。

- デバイス マネージャーで有線 LAN アダプターのプロパティを開き、「電源の管理」の「このデバイスで、コンピューターのスタンバイ状態を解除できるようにする」と「Magic Packet でのみ、コンピューターのスタンバイ状態を解除できるようにする」をオンにし、「詳細設定」の「Wake on Magic Packet」を有効にします。
- 電源オフ (シャットダウン) から起こす場合は、BIOS/UEFI で Wake on LAN を有効にし、Windows の「高速スタートアップ」をオフにします。
- Wi-Fi 接続やモダンスタンバイの PC では、機種によって起動できません。有線 LAN を推奨します。
- 起動後に接続を受け付けるには、サーバーを Windows サービスとして登録しておきます。

### インターネット経由 (SSH のポート転送) で使う

SSH のポート転送では、画面・音声・ファイル転送の TCP 接続がすべて SSH の 1 本の接続に入ります。大きな画面更新の後ろで音声が待たされ、音が途切れることがあるため、音声用にもう 1 本トンネルを張り、`audio_port` でそちらへ向けます。どちらのトンネルも転送先はサーバーの同じポートです。

```powershell
ssh -N -L 15901:192.0.2.10:5901 user@gateway.example
```

```powershell
ssh -N -L 15902:192.0.2.10:5901 user@gateway.example
```

```json
{
  "client": {
    "connections": [
      {
        "name": "自宅 PC (SSH 転送)",
        "target": "127.0.0.1::15901",
        "audio": true,
        "audio_port": 15902,
        "min_quality": 3,
        "stats": true,
        "log_file": "ruvnc-client.log",
        "tls": {
          "ca": "ca.pem",
          "cert": "client.pem",
          "key": "client-key.pem"
        }
      }
    ]
  }
}
```

- 音声用のトンネルにつながらない場合、クライアントは画面と同じポート (上の例では 15901) で音声を受けます。音声が途切れやすくなるだけで、再生は続きます。ログには `Audio port ... failed` と記録されます。サーバー側で `audio_port` を画面と別にしている場合、画面のポートでは音声を受け付けないため、この切り替えは働きません。
- `ssh` に `-C` (圧縮) は付けないでください。JPEG や H.264 はそれ以上小さくならず、遅延が増えるだけです。
- 動画が中心なら、サーバーに `gpu_kbps` (例: 3000) を設定し、クライアントで `"encoding": "gpu"` を指定すると、H.264 で送るため同じ帯域でも滑らかになります。対応条件は [GPU 画面転送](#gpu-画面転送) を参照してください。
- 画質が粗い場合は `min_quality` を上げます。下げ幅が小さくなる分、回線が細いと更新の間隔が空きます。
- 状態表示やログの「回線の推定」は、画面の更新を受信するのにかかった時間から求めます。サーバーは更新をすべて圧縮してから送るため、圧縮にかかった時間は推定に入りません。サーバーは動画の端も小さな領域に分けずに JPEG で送ります。どちらもサーバーが 0.7.11 以降の場合です。

### Android から Web クライアントで使う (`--web-port`)

Android 端末の Chrome から、ConnectBot の SSH トンネル経由で接続する Web クライアント (PWA) です。設計は [Web クライアント設計](Webクライアント設計.md) にまとめています。

Web クライアントは次の手順でビルドし、サーバーの EXE と同じフォルダーの `web` に置きます (初回だけ `rustup target add wasm32-unknown-unknown` が必要です)。`-Destination` を省略すると `web\dist` にだけ作ります。

```powershell
.\scripts\build-web.ps1 -Destination 'C:\Program Files\ruVNC'
```

- サーバーに `web_port` (例: 5800) を設定するか、`--web-port 5800` を付けて起動します。待ち受けは `listen` の値によらず `127.0.0.1` だけで、画面と音声のポートとは別の番号にします。
- このポートでは、`web_root` のファイル (PWA) を HTTP で配信し、`/ws` の WebSocket を TLS なしの RFB につなぎます。認証は VNC パスワードです。暗号化は SSH が受け持つため、ポートを直接外部に公開しないでください。
- TLS (相互認証) を設定したサーバーでも同時に使えます。音声とファイル転送は Web クライアントでは使えません。
- ConnectBot では、サーバー PC (または SSH の踏み台) への接続に、ポート転送を `ローカル 5800 → 127.0.0.1:5800` で追加します。Chrome で `http://127.0.0.1:5800/` を開きます。ローカル側のポートを変えると別のアプリとして扱われ、インストールした PWA や保存した接続先が引き継がれないため、番号は固定にします。
- 長く使う場合は、ConnectBot の常駐通知を有効にし、電池の最適化の対象から外します。バックグラウンドで止められるとトンネルが切れます。
- ブラウザからの WebSocket は、ページと同じ配信元 (`http://127.0.0.1:5800`) からの接続だけを受け付けます。
- 接続画面で VNC パスワード、画質、操作方法を選びます。パスワードは保存しません。Chrome のメニューの「ホーム画面に追加」(または「アプリをインストール」) で PWA として起動できます。
- 操作方法は 2 種類で、下のツールバーの「タッチ」「パッド」で切り替えます。
  - タッチ: 触れた位置をクリックします。長押しで右クリック、1 本指で動かすと左ボタンのドラッグです。
  - トラックパッド: 1 本指でカーソルを動かし、軽く触れるとクリック、長押しの後に動かすとドラッグです。
  - どちらも、2 本指で上下に動かすとホイール、2 本指で広げる・狭めると拡大と移動、2 本指で軽く触れると右クリックです。
- ⌨ でソフトウェアキーボードを開きます。日本語は確定した文字を送ります。Ctrl、Alt、Shift は押すと次の 1 キーにだけ掛かります。C-A-Del は Ctrl+Alt+Del を送ります (サーバーで `allow_sas` が必要です)。「全体」で画面全体の表示に戻し、画面を送り直してもらいます。
- 現在の Web クライアントは画面と操作だけに対応しています。クリップボード、複数画面・仮想デスクトップの切り替え、音声、ファイル転送には対応していません。

### Ctrl+Alt+Del を送る (`--allow-sas`)

クライアントのメニューの Ctrl+Alt+Del (鍵のアイコン) は、UltraVNC と同じキー列 (Ctrl、Alt、Delete) を送ります。サーバーは UltraVNC と同じく、起動方法に応じて次のように処理します。

| サーバーの起動方法 | 処理 |
| --- | --- |
| `--service --allow-sas` で登録したサービス | ワーカーがサービスに依頼し、サービスが Windows の `SendSAS` を呼びます。ロック画面やサインイン画面を開けます。 |
| `--uac --allow-sas` の管理者コンソール | SYSTEM 権限の補助プロセスが `SendSAS` を呼びます。 |
| 上記以外 (`--allow-sas` なし、利用者として単独起動) | 代わりにタスク マネージャーを開きます。SYSTEM 権限のワーカーでは、権限が上がるため何もしません。 |

`--allow-sas` 付きで登録すると、Windows のポリシー `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System` の `SoftwareSASGeneration` にサービスを許可する値 (1) を加えます (UltraVNC の `-softwarecad` と同じ設定)。登録を削除しても、この値は元に戻しません。既存のサービスで使うには、`--service-uninstall` で削除してから登録し直します。

```powershell
.\ruvnc.exe server --service --allow-sas
```

JSON では `"allow_sas": true` を指定します。署名済み UIAccess で配備したサーバーは、従来どおり自分で `SendSAS` を呼びます。

## TLS 証明書の期限確認と更新

### 有効期限を確認する

証明書の有効期限を延ばすには、再発行と入れ替えが必要です。初回の LAN 試験用証明書ではサーバー・クライアントが90日、CA が365日です。期限の30日前を目安に作業してください。

現行の証明書があるフォルダーで確認します。`notAfter` が有効期限で、OpenSSL は GMT で表示します。`-checkend 2592000` の終了コードが 0 以外なら、30日以内に失効するか、証明書を読み取れていません。

```powershell
openssl x509 -in ca.pem -noout -dates -checkend 2592000
openssl x509 -in server.pem -noout -dates -checkend 2592000
openssl x509 -in client.pem -noout -dates -checkend 2592000
```

### 再発行する

発行担当 PC で手順書のコマンドを使います。通常の再発行では `$existingCaDir` に既存の CA フォルダーを指定し、CA も更新するときは空欄にします。出力先は `$out` です。 [TLS 証明書の発行手順](TLS証明書の発行と設定.md#2-証明書を発行する)

### サーバーとクライアントで入れ替える

1. 現行の PEM ファイルと起動設定を退避します。サーバーは起動時に証明書を読み込むため、以下のサーバー側変更にはプロセスの再起動が必要です。再起動に備え、サーバーを現地などから操作できる状態で作業します。
2. CA を更新する場合は、旧 CA フォルダー `$currentCa` と新 CA フォルダー `$out` の公開証明書をまとめた移行用 PEM を先に作ります。`Get-Content "$currentCa/ca.pem","$out/ca.pem" | Set-Content "$out/ca-overlap.pem" -Encoding ascii` を実行し、両端の `--tls-ca` をこの PEM に切り替えます。旧証明書のままで両端を再起動し、接続できることを確認します。現在の CA で再発行した場合は、既存の `ca.pem` をそのまま使います。
3. サーバー側で `server.pem` と `server-key.pem` を新しいペアに交換して再起動します。接続先名を照合する旧クライアントは、新しい証明書に交換する前に更新します。
4. クライアントを終了し、手元の `client.pem` と `client-key.pem` を新しいペアに交換します。同じポートへ再接続し、画面、入力、音声を確認します。接続できない場合は、旧証明書が有効な間に退避したファイルと起動設定を復元して起動します。
5. CA を更新した場合は、すべてのクライアントの切り替え後に両端の `--tls-ca` を新 CA だけの `ca.pem` に切り替えます。サーバーを再起動し、新証明書で再接続します。

この手順は TLS 証明書の更新です。**サーバ更新** メニューは EXE を差し替える機能で、証明書の入れ替えには上記の配置と再起動が必要です。[OpenSSL x509](https://docs.openssl.org/3.0/man1/openssl-x509/) · [OpenSSL verify](https://docs.openssl.org/3.0/man1/openssl-verify/)

## GPU 画面転送

0.7.5 から利用できる試験機能です。

`scripts\release-local.ps1 -Trial` は、通常と同じ更新鍵で署名・検証した試験版を `target\deploy-trial\server` と `client` に出力します。試験サーバーはログオン中のデスクトップで、別フォルダーと空きポートを使い、相互 TLS と `update_key` を設定して起動します。試験版の更新は試験ポートへの接続から **サーバ更新** を使います。

Windows サーバーで `--gpu-kbps 4000`（設定ファイルでは `gpu_kbps`）、Windows ビューアで `--encoding gpu` を指定します。サーバーは DXGI で取得した画面を GPU 上で色変換・H.264 圧縮し、相互 TLS の RFB 接続で転送します。ビューアは GPU で復号し、Direct3D で表示します。GPU 転送中は両端で非圧縮画像の CPU への読み戻しを省きます。送信は最大約 30 FPS で、ビットレートの指定値はエンコーダーの目標値です。0.7.5 の両端が対応している場合は、更新要求を最大 2 件まで先行させて往復待ちを短くします。

GPU 転送の対象は単一接続、縦横が偶数の解像度、回転なしの通常デスクトップです。旧版、複数接続、未対応 GPU、失敗時、`--lossless` 指定時は従来の方式を使います。`ruvnc gpu-probe` で合成画像のハードウェア圧縮・復号を確認できます。

LAN では同じ動画・解像度・音声設定で `--encoding auto` と `--encoding gpu` を切り替え、`--stats` の表示 FPS・受信速度と、入力遅延・文字の視認性を比較します。WAN 相当の例は追加 RTT 40 ms・下り 10 Mbit/s・上り 2 Mbit/s と、追加 RTT 80 ms・下り 3 Mbit/s・上り 1 Mbit/s です。Python 3.11 以降で以下を実行し、ビューアを `127.0.0.1::15902` に接続します。接続先に `127.0.0.1` を指定できるサーバー証明書を使います。リレーは TCP ストリームの帯域と遅延を制御します。パケット損失や TCP 再送の影響は、実回線またはパケット単位の回線制御で評価します。

```powershell
python .\scripts\wan-relay.py 192.0.2.10 5902 --rtt-ms 40 --down-kbps 10000 --up-kbps 2000
```

## サーバー更新と署名

### 更新の流れ

署名はリリース EXE 全体と版番号を対象とする Ed25519 の別ファイル署名です。次のコマンドを、ビルド・署名を担当する PC で実行します。

```powershell
.\target\release\ruvnc.exe update-keygen data
.\target\release\ruvnc.exe update-sign data\update-private.pk8 data\ruvnc.exe.sig
.\target\release\ruvnc.exe update-verify data\update-public.bin data\ruvnc.exe.sig
```

- 更新用公開鍵 `update-public.bin` をサーバーに配置し、`--update-key` で指定します。秘密鍵 `update-private.pk8` は署名する PC だけに保存します。`update-keygen` は既存の鍵を再利用します。
- 新版の `ruvnc.exe` と、その署名 `ruvnc.exe.sig` をクライアント側の同じフォルダーに配置します。署名を別の場所に置く場合はクライアントに `--update-signature FILE` を指定します。
- 相互 TLS で接続後、メニューの **サーバ更新** を選ぶと、サーバーが署名と版番号を確認します。稼働中の EXE を一時コピーしたプロセスが、終了を待ってからインストール先の `ruvnc.exe` を差し替えます。起動引数、作業フォルダー、環境、VNC パスワードを引き継いで待ち受けを再開し、成功時は旧 EXE を削除します。新版が待受を開始できなければ、旧 EXE を復元して起動します。プロンプトで入力したパスワードは更新時にプロセス間で引き継ぎます。
- `data/`、`target/`、更新用一時フォルダーは Git 管理外です。各ファイルの用途は「Git 管理外のファイル」を参照し、配布先ごとに必要なものだけをコピーしてください。

### サーバー PC で EXE を手動で差し替える

クライアントの **サーバ更新** を使わずに、サーバー PC 上で `ruvnc.exe` を入れ替える手順です。次のような場合に使います。

- 署名鍵や `update_key` を設定していない
- 旧版の更新機能に不具合がある、または相互 TLS で接続できない
- 版番号を下げて旧版に戻す (サーバ更新は同じ版以下を受け付けません)

手動で差し替える場合、`ruvnc.exe.sig` による署名の確認は行いません。新しい EXE は、`release-local.ps1` の配布先 (`target\release-deploy` など) や `target\release` から、信頼できる経路でサーバー PC にコピーしてください。差し替えると接続中のクライアントは切断されるため、待受の再開後に再接続します。

#### Windows サービスで動かしている場合

##### サービスを再登録して更新する

`release-local.ps1` で `target\deploy-service-5901\server\ruvnc.exe` を更新してから、管理者として起動した PowerShell で実行します。

```powershell
.\scripts\release-service.ps1
```

スクリプトは `ruVNC` サービスを停止し、`%ProgramFiles%\ruVNC\ruvnc.exe` を差し替えて、サービスの削除・再登録・起動を行います。再登録には同じフォルダーの `ruvnc.json` のサーバー設定と証明書を使います。`server.password` は省略し、途中で表示されるダイアログに VNC パスワードを入力します。

サービスを削除すると、以前のサービス起動設定とログが削除されます。完了時に「ruVNC サービスの起動を確認しました。」と表示されます。

##### EXE を手動で差し替える

管理者 PowerShell で実行します。`$new` には、サーバー PC にコピーした新しい EXE のパスを指定します。

```powershell
$new = 'C:\Users\Public\ruvnc.exe'
Set-Location (Join-Path $env:ProgramFiles 'ruVNC')
Stop-Service ruVNC
Copy-Item .\ruvnc.exe .\ruvnc.exe.prev -Force
Copy-Item $new .\ruvnc.exe -Force
Start-Service ruVNC
Get-Content .\service-config\service.log -Tail 5
```

- サービスの登録をやり直す必要はありません。登録時の引数、VNC パスワード、更新用公開鍵は `service-config\` に保存されており、そのまま引き継がれます。登録内容は `"%ProgramFiles%\ruVNC\ruvnc.exe" run-service` を起動するだけなので、同じパスの EXE を差し替えれば新版が起動します。
- `Stop-Service` でサービスとワーカーの両方が終了します。`ruvnc.exe` を上書きできない場合は、タスクマネージャーなどで `ruvnc.exe` が残っていないか確認してください。
- `service.log` に `ruVNC <新しい版番号> service started` と `worker started in session ...` が出れば起動しています。待受アドレスは、続く `TLS RFB listening on ...` の行で確認します。
- Windows ファイアウォールの規則は EXE のパスで許可しているため、変更不要です。
- 旧版に戻す場合は、同じ手順で `ruvnc.exe.prev` を `ruvnc.exe` にコピーします。

証明書・鍵や `update-public.bin` も入れ替える場合は、サービスの停止中に同じフォルダーへ上書きします。同じファイル名で置けば登録はそのままで使えます。待受ポート、`uac`、ファイル転送などの設定を変える場合は、EXE の差し替えでは反映されないため、`.\ruvnc.exe server --service-uninstall` で削除してから `server --service` で登録し直します。

#### 前面のコンソールや `--uac` の管理者コンソールで動かしている場合

1. サーバーを終了します (Ctrl+C。`--uac` の管理者コンソールでは Enter でも終了します)。
2. 起動に使っているフォルダーの `ruvnc.exe` を、必要なら `ruvnc.exe.prev` に退避してから新しい EXE で上書きします。
3. 同じ引数で起動し直します。

`--uac` の管理者コンソールでは、起動のたびに `ruvnc.exe` を `%ProgramFiles%\ruVNC-UAC` にコピーして補助プロセスを登録します。そのため、このフォルダーを手で更新する必要はありません。

#### 版を確認する

差し替えた EXE の版は、同じフォルダーで次のように確認できます。

```powershell
.\ruvnc.exe --version | Out-Host
```

クライアントとサーバーの版が違っても接続はできます。ただし、次回以降に **サーバ更新** を使う場合は、クライアント側に置く EXE がサーバーより新しい版である必要があります。

## Git 管理外のファイル

鍵・証明書・署名や接続設定は Git 管理外の `data/` などに保管します。秘密鍵やパスワードを含むファイルは、関係者だけが読めるようにしてください。ビルド出力の `target/` も Git 管理外で、`cargo clean` で削除されます。

[基本設計](基本設計.md)
