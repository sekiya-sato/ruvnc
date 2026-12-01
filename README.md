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

CA 秘密鍵を保管している PC のリポジトリ直下で実行します。次の例では、サーバー・クライアントの証明書と秘密鍵を新しく作ります。接続先が異なる場合は `subjectAltName` を実際の接続先に合わせてください。DNS 名で接続する場合は `DNS:vnc.example.com` のように指定します。

通常は `$renewCa = $false` のまま、現在の CA で発行します。CA も更新するときは `$true` にします。新しい証明書の有効期間は、端末用が `$leafDays`、新しい CA が `$caDays` です。現在の CA の残り期間が端末証明書の発行期間より短い場合は、先に CA を更新してください。

```powershell
$openssl = 'openssl' # PATH にない場合は openssl.exe の絶対パス
$currentCa = (Resolve-Path data/tls-5901).Path
$renewCa = $false
$leafDays = 90
$caDays = 365
$next = (New-Item -ItemType Directory "data/tls-renewal-$(Get-Date -Format yyyyMMdd-HHmmss)" -ErrorAction Stop).FullName

function Invoke-OpenSsl {
    & $openssl @args
    if ($LASTEXITCODE -ne 0) { throw 'OpenSSL に失敗しました。配置前に出力を確認してください。' }
}

$issuer = $currentCa
if ($renewCa) {
    @"
[req]
distinguished_name = dn
x509_extensions = ca_ext
[dn]
[ca_ext]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
"@ | Set-Content "$next/ca.cnf" -Encoding ascii

    Invoke-OpenSsl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$next/ca-key.pem"
    Invoke-OpenSsl req -new -x509 -config "$next/ca.cnf" -key "$next/ca-key.pem" -days $caDays -subj '/CN=RUvnc CA' -out "$next/ca.pem"
    $issuer = $next
}

Invoke-OpenSsl x509 -in "$issuer/ca.pem" -noout -checkend ($leafDays * 86400)
foreach ($role in 'server', 'client') {
    $purpose = "${role}Auth"
    $extensions = @(
        'basicConstraints=critical,CA:FALSE'
        'keyUsage=critical,digitalSignature'
        "extendedKeyUsage=$purpose"
        'subjectKeyIdentifier=hash'
        'authorityKeyIdentifier=keyid:always'
    )
    if ($role -eq 'server') { $extensions += 'subjectAltName=IP:192.0.2.10' }
    $extensions | Set-Content "$next/$role.ext" -Encoding ascii

    Invoke-OpenSsl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$next/$role-key.pem"
    Invoke-OpenSsl req -new -key "$next/$role-key.pem" -subj "/CN=RUvnc $role" -out "$next/$role.csr"
    $serial = '0x' + [guid]::NewGuid().ToString('N')
    Invoke-OpenSsl x509 -req -in "$next/$role.csr" -CA "$issuer/ca.pem" -CAkey "$issuer/ca-key.pem" -set_serial $serial -days $leafDays -extfile "$next/$role.ext" -out "$next/$role.pem"
    Invoke-OpenSsl x509 -in "$next/$role.pem" -noout -dates
}
Invoke-OpenSsl verify -x509_strict -purpose sslserver -verify_ip 192.0.2.10 -CAfile "$issuer/ca.pem" "$next/server.pem"
Invoke-OpenSsl verify -x509_strict -purpose sslclient -CAfile "$issuer/ca.pem" "$next/client.pem"
```

CA 秘密鍵 `ca-key.pem` は発行用 PC に保管します。サーバーにはサーバー秘密鍵だけを、クライアントには自分のクライアント秘密鍵だけを配置します。クライアントを複数使っている場合は端末ごとに発行し、それぞれの証明書を許可リストに追加します。

### サーバーとクライアントで入れ替える

1. 現行の PEM ファイルと起動設定を退避します。サーバーは起動時に証明書を読み込むため、以下のサーバー側変更にはプロセスの再起動が必要です。再起動に備え、サーバーを現地などから操作できる状態で作業します。
2. CA を更新する場合は、旧 CA と新 CA の公開証明書をまとめた移行用 PEM を先に作ります。`Get-Content "$currentCa/ca.pem","$next/ca.pem" | Set-Content "$next/ca-overlap.pem" -Encoding ascii` を実行し、両端の `--tls-ca` をこの PEM に切り替えます。旧証明書のままで両端を再起動し、接続できることを確認します。現在の CA で再発行した場合は、既存の `ca.pem` をそのまま使います。
3. サーバー側で `server.pem` と `server-key.pem` を新しいペアに交換します。新しいクライアント証明書は `client-next.pem` としてサーバーにも配置し、起動設定に `--allow-client client.pem --allow-client client-next.pem` の両方を指定して再起動します。ポート、パスワード、音声、更新公開鍵の設定は引き継ぎます。
4. クライアントを終了し、手元の `client.pem` と `client-key.pem` を新しいペアに交換します。同じポートへ再接続し、画面、入力、音声を確認します。接続できない場合は、旧証明書が有効な間に退避したファイルと起動設定を復元して起動します。
5. すべてのクライアントの切り替え後、サーバーの `--allow-client` から旧証明書を外します。CA も更新した場合は、両端の `--tls-ca` を新 CA だけの `ca.pem` に切り替えます。サーバーを再起動し、新証明書で再接続します。

この手順は TLS 証明書の更新です。**サーバ更新** メニューは EXE を差し替える機能で、証明書の入れ替えには上記の配置と再起動が必要です。[OpenSSL x509](https://docs.openssl.org/3.0/man1/openssl-x509/) · [OpenSSL verify](https://docs.openssl.org/3.0/man1/openssl-verify/)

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
