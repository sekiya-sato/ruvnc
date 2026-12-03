# ruVNC の TLS 証明書を発行・設定する

Windows で ruVNC 同士を相互 TLS で接続する手順です。例では別々の PC を使い、サーバーに `192.0.2.10::5901` で接続します。IP アドレスとポートは自分の環境に合わせてください。

## 1. 接続時に何を確認するか

CA（認証局）は、サーバー証明書とクライアント証明書に署名する発行元です。各 PC は自分の証明書を提示し、それに対応する秘密鍵を持っていることを通信中に証明します。

1. クライアントは、サーバー証明書が信頼する CA から発行され、有効期限内で、接続先の IP または DNS 名が証明書の SAN（接続先として使える名前の一覧）に含まれていることを確認します。
2. サーバーは、クライアント証明書の発行元と期限を確認し、その証明書が `allow_client` に登録された証明書と一致することを確認します。
3. 証明書の確認後、暗号化された通信内で VNC パスワードを確認します。

ruVNC は `ruvnc.json` で指定した PEM ファイルを直接読み込みます。Windows の証明書ストアへの登録は不要です。

### 接続数の上限と EXE の署名

- 画面を利用するには、許可リストにあるクライアント証明書と対応する秘密鍵、VNC パスワードが必要です。相互 TLS が確認するのは通信相手の鍵の所持です。
- 相互 TLS モードでは、認証途中や音声などを含めてサーバーが同時に処理する接続は最大48本です。満杯のときは新しく到着した TCP 接続を閉じます。TLS ハンドシェイクの制限時間は6秒で、画面セッションは最大8件です。これらは同時接続数の制限です。短時間に接続が集中すると、正規の利用者も一時的につながりにくくなる場合があります。
- 遠隔の **サーバ更新** では、サーバーが受け取った更新用 EXE の電子署名と版番号を確認します。接続時に動作中の EXE の署名を照合する処理はありません。 [README のサーバー更新と署名](../README.md#サーバー更新と署名)

## 2. 証明書を発行する

発行担当の PC で、リポジトリのルートに移動して PowerShell を開きます。OpenSSL 3.x の `openssl version` が動くことを確認してください。PATH にない場合は、下の `$openssl` を `openssl.exe` のフルパスに変更します。

接続先を `$serverHost` に指定します。DNS 名で接続する場合は、たとえば `vnc.example.com` に変更して `$useDnsName = $true` にします。SSH トンネルを使ってクライアントから `127.0.0.1` に接続する構成では、下の発行例で `$san` を組み立てた直後に `$san += ',IP:127.0.0.1'` を追加します。

新規構成では `$existingCaDir` を空欄にします。既存環境に PC を追加する場合は、現在の `ca.pem` と `ca-key.pem` がある発行用フォルダーを指定します。例の有効期間は CA が365日、端末証明書が90日です。発行物は Git 管理外の `data` 配下に新しいフォルダーを作って保存します。

### CA を用意する

```powershell
$openssl = 'openssl'
$serverHost = '192.0.2.10'
$useDnsName = $false
$clientName = 'viewer-pc01'
$existingCaDir = ''
$leafDays = 90

function Invoke-OpenSsl {
    & $openssl @args
    if ($LASTEXITCODE -ne 0) { throw 'OpenSSL が失敗しました。直前のエラーを確認してください。' }
}

Invoke-OpenSsl version
$out = (New-Item -ItemType Directory "data/tls-issue-$(Get-Date -Format yyyyMMdd-HHmmss-fff)" -ErrorAction Stop).FullName

@'
[req]
distinguished_name = dn
x509_extensions = ca_ext
[dn]
[ca_ext]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
'@ | Set-Content "$out/req.cnf" -Encoding ascii -ErrorAction Stop

$issuer = $out
if ($existingCaDir) {
    $issuer = (Resolve-Path -LiteralPath $existingCaDir -ErrorAction Stop).Path
} else {
    Invoke-OpenSsl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -aes-256-cbc -out "$out/ca-key.pem"
    Invoke-OpenSsl req -new -x509 -config "$out/req.cnf" -key "$out/ca-key.pem" -sha256 -days 365 -subj '/CN=ruVNC CA' -out "$out/ca.pem"
}

Invoke-OpenSsl x509 -in "$issuer/ca.pem" -noout -checkend (($leafDays + 1) * 86400)
```

新しい CA の秘密鍵を作るときはパスフレーズを設定します。CA で署名するときにも入力します。`checkend` で止まった場合は、CA の残存期間に合わせて端末証明書の期間を短くするか、CA の更新を計画してください。

### サーバーとクライアントの証明書を作る

同じ PowerShell で続けます。秘密鍵から CSR（証明書の発行依頼）を作り、CA が署名して証明書を発行します。サーバーには `serverAuth` と接続先の SAN、クライアントには `clientAuth` を指定します。

```powershell
$san = if ($useDnsName) { "DNS:$serverHost" } else { "IP:$serverHost" }
$nameCheck = if ($useDnsName) { '-verify_hostname' } else { '-verify_ip' }

foreach ($role in 'server', 'client') {
    $extensions = @(
        'basicConstraints=critical,CA:FALSE'
        'keyUsage=critical,digitalSignature'
        "extendedKeyUsage=$($role)Auth"
        'subjectKeyIdentifier=hash'
        'authorityKeyIdentifier=keyid:always'
    )
    $name = $clientName
    if ($role -eq 'server') {
        $extensions += "subjectAltName=$san"
        $name = $serverHost
    }
    $extensions | Set-Content "$out/$role.ext" -Encoding ascii -ErrorAction Stop

    Invoke-OpenSsl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$out/$role-key.pem"
    Invoke-OpenSsl req -new -config "$out/req.cnf" -key "$out/$role-key.pem" -subj "/CN=$name" -out "$out/$role.csr"
    $serial = '0x' + [guid]::NewGuid().ToString('N')
    Invoke-OpenSsl x509 -req -in "$out/$role.csr" -CA "$issuer/ca.pem" -CAkey "$issuer/ca-key.pem" -set_serial $serial -sha256 -days $leafDays -extfile "$out/$role.ext" -out "$out/$role.pem"
}

Invoke-OpenSsl verify -x509_strict -purpose sslserver $nameCheck $serverHost -CAfile "$issuer/ca.pem" "$out/server.pem"
Invoke-OpenSsl verify -x509_strict -purpose sslclient -CAfile "$issuer/ca.pem" "$out/client.pem"
Write-Host "証明書と端末の秘密鍵は $out"
Write-Host "配布する CA 証明書は $issuer/ca.pem"
```

両方の検証で `OK` が出てから配布します。端末の秘密鍵は ruVNC が起動時に直接読むため、この例ではパスフレーズなしの PEM にしています。発行・転送・配置の各段階で読み取れる人を限定してください。クライアントを追加するときは端末ごとに別の鍵と証明書を発行し、サーバーの許可リストに追加します。

## 3. 配置と設定

各 PC で `ruvnc.exe` と同じフォルダーに次のファイルを置きます。

| ファイル | 配置先 | 用途 |
| --- | --- | --- |
| `ca.pem` | サーバーとクライアント | 相手の証明書の発行元を確認 |
| `server.pem`、`server-key.pem` | サーバー | サーバー自身の証明書と秘密鍵 |
| `client.pem` | サーバーと、その証明書を使うクライアント | クライアント自身の証明書。サーバーでは許可リストに使用 |
| `client-key.pem` | その証明書を使うクライアント | クライアント自身の秘密鍵 |
| `ca-key.pem` | 発行担当 PC の保管場所 | 発行・再発行時の署名 |

`ca.pem` は発行担当から受け取ったものを使ってください。秘密鍵はアクセスを限定して保管し、メール添付や Git への登録を避けます。クライアントが複数あるときは、サーバー側で `client-pc01.pem`、`client-pc02.pem` のように別名で保存できます。

### サーバー側の ruvnc.json

```json
{
  "server": {
    "listen": "0.0.0.0",
    "port": 5901,
    "tls": {
      "ca": "ca.pem",
      "cert": "server.pem",
      "key": "server-key.pem"
    },
    "allow_client": ["client.pem"]
  }
}
```

`0.0.0.0` はすべての IPv4 インターフェースで待ち受ける指定です。待受を限定する場合はサーバー PC の該当する IP を指定し、Windows ファイアウォールでは必要な接続元から TCP 5901 を許可します。PowerShell で `.\ruvnc.exe server | Out-Host` を実行し、VNC パスワード（印字可能な ASCII 1〜8文字）を設定します。

### クライアント側の ruvnc.json

```json
{
  "client": {
    "target": "192.0.2.10::5901",
    "tls": {
      "ca": "ca.pem",
      "cert": "client.pem",
      "key": "client-key.pem"
    }
  }
}
```

`target` は `IP または DNS 名::ポート` の形式です。`ruvnc.exe` をダブルクリックし、サーバーで設定した VNC パスワードを入力します。画面が表示され、操作できることを確認します。

## 4. 接続できないとき

| 症状 | 確認すること |
| --- | --- |
| TCP 接続に失敗する | サーバーが起動しているか、`target` と待受ポートが一致するか、Windows ファイアウォールで許可されているかを確認します。 |
| サーバーの名前が一致しない | `target` のホスト部分を SAN と照合します。IP 接続では `IP:`、DNS 名での接続では `DNS:` の SAN が必要です。 |
| 証明書の検証に失敗する | 配置先の `ca.pem`、各証明書の用途と期限、PC の時計、証明書と秘密鍵の組み合わせを確認します。 |
| サーバーがクライアントを拒否する | クライアントが提示する証明書と、サーバーの `allow_client` に登録した証明書を照合します。再発行した場合は新しい証明書を登録し、サーバーを再起動します。 |
| VNC 認証に失敗する | サーバーに設定した VNC パスワードを確認します。 |

有効期限は `openssl x509 -in server.pem -noout -dates` の `notAfter` で確認できます。`ca.pem` と `client.pem` も同様に確認します。`allow_client` の照合に使うファイルが手元と同じ証明書かを確かめるには、各 PC で `openssl x509 -in client.pem -noout -sha256 -fingerprint` を実行し、出力を比較します。

## 5. 更新と利用停止

- 期限が近づいたら、現在の CA で新しい証明書を発行し、証明書と秘密鍵をペアで入れ替えます。先に新しいクライアント証明書をサーバーで許可し、切り替え後に旧証明書の登録を外します。
- クライアントの紛失や利用停止時は、対象の証明書を `allow_client` から外してサーバーを再起動します。
- サーバーは起動時に証明書を読み込みます。Windows サービスで `allow_client` などの設定を変更するときは、README の手順に従ってサービスを再登録します。CA の更新は両側の信頼設定に関わるため、README の移行手順を使います。 [README の TLS 証明書の期限確認と更新](../README.md#tls-証明書の期限確認と更新) · [Windows サービスの手順](../README.md#windows-サービスとしてインストールする)

発行・検証コマンドの詳細は OpenSSL の公式マニュアルを参照してください。 [openssl req](https://docs.openssl.org/3.0/man1/openssl-req/) · [openssl x509](https://docs.openssl.org/3.0/man1/openssl-x509/) · [openssl verify](https://docs.openssl.org/3.0/man1/openssl-verify/)
