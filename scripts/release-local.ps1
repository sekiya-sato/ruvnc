<#
.SYNOPSIS
    ruVNC のローカルリリース: テスト、リリースビルド、更新署名、配布フォルダーへのコピーを行う。

.DESCRIPTION
    1. 作業ツリーがコミット済みであることを確認する (-AllowDirty で省略)
    2. cargo test --locked (-SkipTests で省略)
    3. cargo build --release --locked
    4. --version が Cargo.toml の版と一致することを確認
    5. data\update-private.pk8 で署名し data\ruvnc.exe.sig を作成、data\update-public.bin で検証
    6. ruvnc.exe / ruvnc.exe.sig / update-public.bin を配布先へコピー
       (既存の ruvnc.exe は ruvnc.exe.prev に退避。ruvnc.json と証明書には触れない)
    7. target\deploy-service-5901 の client / server と target\commonclient も同じ EXE に更新 (-NoDeployFolder で省略)
    8. 配布先の EXE で署名を再検証

    版番号は事前に Cargo.toml で上げ、Cargo.lock を更新してコミットしておく。

.EXAMPLE
    .\scripts\release-local.ps1

.EXAMPLE
    .\scripts\release-local.ps1 -Destination .\target\release-deploy -SkipTests
#>
[CmdletBinding()]
param(
    # 配布先フォルダー
    [string]$Destination = $env:RUVNC_RELEASE_DESTINATION,
    # 署名鍵のフォルダー (既定: リポジトリの data)
    [string]$DataDir,
    [switch]$SkipTests,
    [switch]$AllowDirty,
    [switch]$NoDeployFolder
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Destination) { $Destination = Join-Path $repo 'target\release-deploy' }
if (-not $DataDir) { $DataDir = Join-Path $repo 'data' }

function Invoke-Checked {
    param([string]$File, [string[]]$Arguments)
    & $File @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "失敗しました (終了コード $LASTEXITCODE): $File $($Arguments -join ' ')"
    }
}

function Step([string]$Message) {
    Write-Host ""
    Write-Host "== $Message" -ForegroundColor Cyan
}

Push-Location $repo
try {
    $match = Select-String -Path 'Cargo.toml' -Pattern '^version = "([^"]+)"' | Select-Object -First 1
    if (-not $match) { throw 'Cargo.toml に version が見つかりません。' }
    $version = $match.Matches[0].Groups[1].Value
    $commit = (git rev-parse --short HEAD).Trim()
    Write-Host "ruVNC $version ($commit) をリリースします。配布先: $Destination"

    $privateKey = Join-Path $DataDir 'update-private.pk8'
    $publicKey = Join-Path $DataDir 'update-public.bin'
    $signature = Join-Path $DataDir 'ruvnc.exe.sig'
    foreach ($file in $privateKey, $publicKey) {
        if (-not (Test-Path $file)) { throw "署名鍵がありません: $file" }
    }

    if (-not $AllowDirty) {
        $dirty = git status --porcelain
        if ($dirty) {
            throw "コミットされていない変更があります。コミットするか -AllowDirty を指定してください。`n$($dirty -join "`n")"
        }
    }

    # 配布先の EXE が起動中だと上書きできない。
    $destinationExe = Join-Path $Destination 'ruvnc.exe'
    $running = Get-Process ruvnc -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ($_.Path -ieq $destinationExe) }
    if ($running) {
        throw "配布先の ruvnc.exe が起動中です (PID $($running.Id -join ', '))。終了してから再実行してください。"
    }

    if (-not $SkipTests) {
        Step 'cargo test --locked'
        Invoke-Checked cargo @('test', '--locked')
    }

    Step 'cargo build --release --locked'
    Invoke-Checked cargo @('build', '--release', '--locked')
    $exe = Join-Path $repo 'target\release\ruvnc.exe'

    $reported = (& $exe --version | Out-String).Trim()
    if ($reported -ne "ruVNC $version") {
        throw "EXE の版 '$reported' が Cargo.toml の $version と一致しません。"
    }
    Write-Host $reported

    Step '更新署名'
    Invoke-Checked $exe @('update-sign', $privateKey, $signature)
    Invoke-Checked $exe @('update-verify', $publicKey, $signature)

    Step "配布: $Destination"
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    if (Test-Path $destinationExe) {
        Copy-Item $destinationExe (Join-Path $Destination 'ruvnc.exe.prev') -Force
        Write-Host '既存の ruvnc.exe を ruvnc.exe.prev に退避しました。'
    }
    Copy-Item $exe $destinationExe -Force
    Copy-Item $signature (Join-Path $Destination 'ruvnc.exe.sig') -Force
    Copy-Item $publicKey (Join-Path $Destination 'update-public.bin') -Force
    if (-not (Test-Path (Join-Path $Destination 'ruvnc.json'))) {
        Write-Warning "配布先に ruvnc.json がありません。README の設定例を参考に作成してください。"
    }

    if (-not $NoDeployFolder) {
        # 署名も配るのはクライアント用フォルダーだけ (サーバーは update-public.bin で検証する)。
        $folders = @(
            @{ Path = 'target\deploy-service-5901\client'; Client = $true },
            @{ Path = 'target\deploy-service-5901\server'; Client = $false },
            @{ Path = 'target\commonclient'; Client = $true }
        )
        foreach ($entry in $folders) {
            $folder = Join-Path $repo $entry.Path
            if (Test-Path $folder) {
                Copy-Item $exe (Join-Path $folder 'ruvnc.exe') -Force
                if ($entry.Client) {
                    Copy-Item $signature (Join-Path $folder 'ruvnc.exe.sig') -Force
                }
                Write-Host "更新: $folder"
            }
        }
    }

    Step '配布先で署名を検証'
    Invoke-Checked $destinationExe @('update-verify', $publicKey, (Join-Path $Destination 'ruvnc.exe.sig'))

    $hash = (Get-FileHash $destinationExe -Algorithm SHA256).Hash
    Write-Host ""
    Write-Host "完了: ruVNC $version ($commit)" -ForegroundColor Green
    Write-Host "  $destinationExe"
    Write-Host "  SHA256 $hash"
}
finally {
    Pop-Location
}
