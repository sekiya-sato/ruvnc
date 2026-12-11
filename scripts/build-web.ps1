<#
.SYNOPSIS
    ruVNC Web クライアント (PWA) をビルドし、web\dist に配置用のファイルをそろえる。

.DESCRIPTION
    1. cargo build -p ruvnc-web --target wasm32-unknown-unknown --release --locked
    2. web\www のファイルと ruvnc_web.wasm を web\dist にコピー
    3. sw.js のキャッシュ名に版と WASM のハッシュを入れる (更新時に古いキャッシュを捨てるため)
    4. -Destination を指定した場合は、そのフォルダーの web にもコピーする
       (サーバーの EXE と同じフォルダーを指定すると、web_root を省略して配信できる)

    初回は rustup target add wasm32-unknown-unknown が必要。

.EXAMPLE
    .\scripts\build-web.ps1

.EXAMPLE
    .\scripts\build-web.ps1 -Destination 'C:\Program Files\ruVNC'
#>
[CmdletBinding()]
param(
    # サーバーの EXE を置いたフォルダー。指定すると、その下の web へコピーする。
    [string]$Destination
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$www = Join-Path $repo 'web\www'
$dist = Join-Path $repo 'web\dist'

& cargo build -p ruvnc-web --target wasm32-unknown-unknown --release --locked | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "cargo build が失敗しました (終了コード $LASTEXITCODE)。wasm32-unknown-unknown のターゲットが入っているか確認してください。"
}
$wasm = Join-Path $repo 'target\wasm32-unknown-unknown\release\ruvnc_web.wasm'

if (Test-Path -LiteralPath $dist) {
    Remove-Item -LiteralPath $dist -Recurse -Force
}
Copy-Item -LiteralPath $www -Destination $dist -Recurse
Copy-Item -LiteralPath $wasm -Destination (Join-Path $dist 'ruvnc_web.wasm')

$version = (Select-String -LiteralPath (Join-Path $repo 'web\Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"').Matches[0].Groups[1].Value
$hash = (Get-FileHash -LiteralPath $wasm -Algorithm SHA256).Hash.Substring(0, 12).ToLowerInvariant()
$sw = Join-Path $dist 'sw.js'
$text = [IO.File]::ReadAllText($sw).Replace('__VERSION__', "$version-$hash")
[IO.File]::WriteAllText($sw, $text, [Text.UTF8Encoding]::new($false))
Write-Host "web\dist を作成しました ($version-$hash)。"

if ($Destination) {
    $target = Join-Path $Destination 'web'
    if (Test-Path -LiteralPath $target) {
        Remove-Item -LiteralPath $target -Recurse -Force
    }
    Copy-Item -LiteralPath $dist -Destination $target -Recurse
    Write-Host "$target にコピーしました。"
}
