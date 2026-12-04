<#
.SYNOPSIS
    管理者 PowerShell からローカルの ruVNC サービスを更新します。

.EXAMPLE
    .\release-service.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
try {
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw '管理者として起動した PowerShell で実行してください。'
    }
}
finally {
    $identity.Dispose()
}

$repo = Split-Path -Parent $PSScriptRoot
$sourceExe = Join-Path $repo 'target\deploy-service-5901\server\ruvnc.exe'
$installDir = Join-Path $env:ProgramFiles 'ruVNC'
$installedExe = Join-Path $installDir 'ruvnc.exe'
$configPath = Join-Path $installDir 'ruvnc.json'
$serviceName = 'ruVNC'
$timeout = [TimeSpan]::FromSeconds(30)

foreach ($file in $sourceExe, $installedExe, $configPath) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
        throw "必要なファイルがありません: $file"
    }
}

function Get-RuvncVersion {
    param([string]$Path)

    # パイプで GUI アプリの終了を待ってバージョンの出力を取得する。
    $reported = (& $Path --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $reported -notmatch '^ruVNC (\d+\.\d+\.\d+)$') {
        throw "ruVNC のバージョンを取得できません: $Path"
    }
    return $Matches[1]
}

$currentVersion = Get-RuvncVersion $installedExe
$newVersion = Get-RuvncVersion $sourceExe
Write-Host "バージョン ${currentVersion} から ${newVersion} へ変更します。"

try {
    $config = Get-Content -LiteralPath $configPath -Raw -Encoding UTF8 | ConvertFrom-Json
}
catch {
    throw "設定ファイルを読み込めません: $configPath"
}
if ($null -eq $config.server) {
    throw "サーバー設定がありません: $configPath"
}
if ($null -ne $config.server.password) {
    throw "入力ダイアログを使うには、サーバー設定の password を省略してください: $configPath"
}

function Invoke-RuvncServiceCommand {
    param([string]$Option)

    # ruVNC は GUI アプリなので、プロセスの終了を明示的に待つ。
    $process = Start-Process -FilePath $installedExe -ArgumentList @('server', $Option) -WorkingDirectory $installDir -Wait -PassThru
    try {
        if ($process.ExitCode -ne 0) {
            throw "ruVNC の $Option に失敗しました (終了コード $($process.ExitCode))。"
        }
    }
    finally {
        $process.Dispose()
    }
}

$service = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
$wasRegistered = $null -ne $service
if ($wasRegistered) {
    try {
        Write-Host 'ruVNC サービスを停止します。'
        if ($service.Status -notin @('Stopped', 'StopPending')) {
            Stop-Service -InputObject $service
        }
        $service.WaitForStatus('Stopped', $timeout)
    }
    finally {
        # 削除後すぐ同じ名前で登録できるよう、サービスのハンドルを閉じる。
        $service.Dispose()
    }
}

Write-Host "EXE を入れ替えます: $installedExe"
Copy-Item -LiteralPath $sourceExe -Destination $installedExe -Force

if ($wasRegistered) {
    Write-Host '既存の ruVNC サービス登録を削除します。'
    Invoke-RuvncServiceCommand '--service-uninstall'
}

Write-Host 'ruVNC サービスを登録します。表示されるダイアログにサーバーの VNC パスワードを入力してください。'
$restartPassword = $env:RUVNC_RESTART_PASSWORD
try {
    $env:RUVNC_RESTART_PASSWORD = $null
    # --service は登録後にサービスを起動する。
    Invoke-RuvncServiceCommand '--service'
}
finally {
    $env:RUVNC_RESTART_PASSWORD = $restartPassword
}

$service = Get-Service -Name $serviceName
try {
    $service.WaitForStatus('Running', $timeout)
    Write-Host 'ruVNC サービスの起動を確認しました。'
}
finally {
    $service.Dispose()
}

Write-Host "バージョン ${newVersion} に変更しました。"
