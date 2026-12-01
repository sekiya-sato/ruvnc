# RUvnc

Windows 11 x64 向けの Rust 製リモートデスクトップです。共通の `ruvnc.exe` を `server` と `client` の引数で切り替えます。

- Windows の主ディスプレイを DXGI で取得し、画面、キーボード、マウスを転送します。既定ポートは TCP 5900 です。
- UltraVNC 互換モードは RFB と VNC パスワードを使用します。RUvnc の相互 TLS モードではシステム音声と署名付きサーバー更新を利用できます。
- クライアントのメニューから Ctrl+Alt+Del などを送れます。Scroll Lock を有効にすると Win キーなどの特殊キーを送ります。RUvnc サーバーで Ctrl+Alt+Del を実行するには、署名済み UIAccess 配備と Windows 側の SAS ポリシーが必要です。
- 複数ディスプレイの合成、仮想ディスプレイドライバーの配備、Windows サービス化は基本設計の後続項目です。

## ビルド

Visual Studio の C++ ビルドツールと Rust の Windows MSVC 環境で実行します。

```powershell
cargo build --release --locked
cargo test --locked
.\target\release\ruvnc.exe --version
```

## 起動引数

### UltraVNC 互換モード

```powershell
.\ruvnc.exe server --listen 0.0.0.0 --port 5901
.\ruvnc.exe client 192.0.2.10::5901
```

サーバーは `--password PASSWORD` で VNC パスワードを受け取ります。省略すると起動時に入力を求めます。パスワードは印字可能な ASCII 1～8 文字です。クライアントも `--password PASSWORD` を指定でき、省略時は `RUVNC_PASSWORD` または入力プロンプトを使います。UltraVNC Viewer でも `192.0.2.10::5901` を使えます。このモードでは画面・入力を暗号化しないため、信頼できるネットワーク内で使ってください。

### RUvnc 相互 TLS モード

CA 証明書、接続先の IP または DNS 名を SAN に持つサーバー証明書と鍵、クライアント証明書と鍵を用意します。サーバーの `--allow-client` には許可するクライアントの証明書を指定します。TLS モードでは双方の証明書を照合し、続いて TLS 内で VNC パスワードを確認します。

```powershell
.\ruvnc.exe server --listen 0.0.0.0 --port 5901 --tls-ca ca.pem --tls-cert server.pem --tls-key server-key.pem --allow-client client.pem --enable-audio --update-key update-public.bin
.\ruvnc.exe client 192.0.2.10::5901 --tls-ca ca.pem --tls-cert client.pem --tls-key client-key.pem --audio
```

音声は双方で有効にした場合に、サーバーの既定の音声出力を WASAPI で取得して Opus で転送します。既定では画面と同じ TCP ポートへの別接続を使います。別ポートを使う場合は、先のコマンドに双方とも `--audio-port 5902` を加えます。

`client` で主に使うオプションは `--view-only`、`--encoding auto|raw|zrle|tight`、`--lossless`、`--stats` です。ポート指定は `host::port`、VNC のディスプレイ番号指定は `host:display` です。

## サーバー更新と署名

署名はリリース EXE 全体と版番号を対象とする Ed25519 の別ファイル署名です。次のコマンドを、ビルド・署名を担当する PC で実行します。

```powershell
.\target\release\ruvnc.exe update-keygen data
.\target\release\ruvnc.exe update-sign data\update-private.pk8 data\ruvnc.exe.sig
.\target\release\ruvnc.exe update-verify data\update-public.bin data\ruvnc.exe.sig
```

- 更新用公開鍵 `update-public.bin` をサーバーに配置し、`--update-key` で指定します。秘密鍵 `update-private.pk8` は署名する PC だけに保存します。`update-keygen` は既存の鍵を再利用します。
- 新版の `ruvnc.exe` と、その署名 `ruvnc.exe.sig` をクライアント側の同じフォルダーに配置します。署名を別の場所に置く場合はクライアントに `--update-signature FILE` を指定します。
- 相互 TLS で接続後、メニューの **サーバ更新** を選ぶと、サーバーが署名と版番号を確認します。稼働中の EXE を一時コピーしたプロセスが、終了を待ってからインストール先の `ruvnc.exe` を差し替えます。起動引数、作業フォルダー、環境、VNC パスワードを引き継いで待ち受けを再開し、成功時は旧 EXE を削除します。新版が待受を開始できなければ、旧 EXE を復元して起動します。プロンプトで入力したパスワードは更新時にプロセス間で引き継ぎます。
- `data/`、`target/`、更新用一時フォルダーは Git 管理外です。試験用の証明書や鍵は配布先ごとに必要なものだけをコピーしてください。

[基本設計](docs/基本設計.md)
