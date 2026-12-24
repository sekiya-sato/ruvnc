<#
.SYNOPSIS
    ruVNC のローカルリリース: テスト、リリースビルド、更新署名、配布フォルダーへのコピーを行う。

.DESCRIPTION
    1. 作業ツリーがコミット済みであることを確認する (-AllowDirty で省略)
    2. cargo test --locked (-SkipTests で省略)
    3. cargo build --release --locked
    4. --version が Cargo.toml の版と一致することを確認
    5. data\update-private.pk8 で署名し data\ruvnc.exe.sig を作成、data\update-public.bin で検証
    6. 配布先の起動中の ruVNC を停止し、ruvnc.exe / ruvnc.exe.sig / update-public.bin をコピー
       (既存の ruvnc.exe は ruvnc.exe.prev に退避。ruvnc.json と証明書には触れない)
    7. target\deploy-service-5901 の client / server と target\commonclient も同じ EXE に更新 (-NoDeployFolder で省略)
    8. 配布先の EXE で署名を再検証し、停止した ruVNC を元の引数で起動

    版番号は事前に Cargo.toml で上げ、Cargo.lock を更新してコミットしておく。

.EXAMPLE
    .\scripts\release-local.ps1

.EXAMPLE
    .\scripts\release-local.ps1 -Destination .\target\release-deploy -SkipTests

.EXAMPLE
    .\scripts\release-local.ps1 -Trial
    target\deploy-trial\server と client に署名済み試験版を出力する。
#>
[CmdletBinding()]
param(
    # 配布先フォルダー
    [string]$Destination = $env:RUVNC_RELEASE_DESTINATION,
    # 署名鍵のフォルダー (既定: リポジトリの data)
    [string]$DataDir,
    [switch]$SkipTests,
    [switch]$AllowDirty,
    [switch]$NoDeployFolder,
    [switch]$Trial
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Destination) { $Destination = Join-Path $repo 'target\release-deploy' }
if (-not $DataDir) { $DataDir = Join-Path $repo 'data' }
if ($Trial) {
    if ($PSBoundParameters.ContainsKey('Destination') -or $NoDeployFolder) {
        throw '-Trial の配布先は target\deploy-trial です。'
    }
    $trialRoot = Join-Path $repo 'target\deploy-trial'
    $Destination = Join-Path $trialRoot 'client'
}

function Invoke-Checked {
    param([string]$File, [string[]]$Arguments)
    # ruvnc.exe is a GUI executable. The pipeline waits for its exit code.
    & $File @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) {
        throw "失敗しました (終了コード $LASTEXITCODE): $File $($Arguments -join ' ')"
    }
}

function Step([string]$Message) {
    Write-Host ""
    Write-Host "== $Message" -ForegroundColor Cyan
}

function Get-RunningRelease([string]$Exe) {
    $sessionId = (Get-Process -Id $PID).SessionId
    foreach ($process in (Get-Process ruvnc -ErrorAction SilentlyContinue)) {
        if ($process.Path -ine $Exe) { continue }
        if ($process.SessionId -ne $sessionId) {
            throw "ruvnc.exe (PID $($process.Id)) は別の Windows セッションで起動中です。"
        }
        $null = $process.Handle
        $instance = Get-CimInstance Win32_Process -Filter "ProcessId = $($process.Id)"
        if ($process.HasExited) { continue }
        if ($instance.CommandLine -notmatch '^\s*(?:"[^"]+"|\S+)(?<Arguments>.*)$') {
            throw "ruvnc.exe (PID $($process.Id)) の起動引数を取得できません。"
        }
        $arguments = $Matches.Arguments.TrimStart()
        $marker = Join-Path ([System.IO.Path]::GetTempPath()) "ruvnc-reconnect-$($process.Id).txt"
        $target = $null
        if (Test-Path -LiteralPath $marker -PathType Leaf) {
            $metadata = Get-Item -LiteralPath $marker
            if ($metadata.LastWriteTimeUtc -ge $process.StartTime.ToUniversalTime() -and $metadata.Length -le 1024) {
                $target = [System.IO.File]::ReadAllText($marker)
            }
        }
        if ($target -and $target -notmatch '["\r\n]|\\$') {
            $options = $arguments -replace '^(?:"client"|client)(?:\s+|$)', ''
            $arguments = ('client "{0}" {1}' -f $target, $options).TrimEnd()
        }
        [pscustomobject]@{
            Process = $process
            Arguments = $arguments
        }
    }
}

function Start-PreviousSessions([string]$Exe, $Sessions) {
    $failed = $false
    foreach ($session in $Sessions) {
        # MCP サーバーは AI のツールが起動する。単独で起動し直しても使われない。
        if ($session.Arguments -match '^"?mcp\b') { continue }
        try {
            $start = [System.Diagnostics.ProcessStartInfo]::new($Exe, $session.Arguments)
            $start.WorkingDirectory = Split-Path -Parent $Exe
            $start.UseShellExecute = $false
            $restarted = [System.Diagnostics.Process]::Start($start)
            Write-Host "再起動: ruvnc.exe (PID $($restarted.Id))"
            $restarted.Dispose()
        }
        catch {
            Write-Warning 'ruvnc.exe の再起動に失敗しました。'
            $failed = $true
        }
    }
    if ($failed) { throw '一部の ruVNC セッションを再起動できませんでした。' }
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
    $cargoTarget = @()
    $buildOutput = Join-Path $repo 'target'
    if ($Trial) {
        $buildOutput = Join-Path $repo 'target\trial-build'
        New-Item -ItemType Directory -Force -Path $buildOutput | Out-Null
        $signature = Join-Path $buildOutput 'ruvnc.exe.sig'
        $cargoTarget = @('--target-dir', $buildOutput)
    }
    foreach ($file in $privateKey, $publicKey) {
        if (-not (Test-Path $file)) { throw "署名鍵がありません: $file" }
    }

    if (-not $AllowDirty) {
        $dirty = git status --porcelain
        if ($dirty) {
            throw "コミットされていない変更があります。コミットするか -AllowDirty を指定してください。`n$($dirty -join "`n")"
        }
    }

    if (-not $SkipTests) {
        Step 'cargo test --locked'
        Invoke-Checked cargo (@('test', '--locked') + $cargoTarget)
    }

    Step 'cargo build --release --locked'
    Invoke-Checked cargo (@('build', '--release', '--locked') + $cargoTarget)
    $exe = Join-Path $buildOutput 'release\ruvnc.exe'

    $reported = (& $exe --version | Out-String).Trim()
    if ($reported -ne "ruVNC $version") {
        throw "EXE の版 '$reported' が Cargo.toml の $version と一致しません。"
    }
    Write-Host $reported

    Step '更新署名'
    Invoke-Checked $exe @('update-sign', $privateKey, $signature)
    Invoke-Checked $exe @('update-verify', $publicKey, $signature)

    if ($Trial) {
        # Check both targets before publishing either role, so a running trial viewer
        # cannot leave one role on the new build and the other on the previous build.
        foreach ($role in 'server', 'client') {
            $trialExe = Join-Path (Join-Path $trialRoot $role) 'ruvnc.exe'
            $sessions = @(Get-RunningRelease $trialExe)
            foreach ($session in $sessions) { $session.Process.Dispose() }
            if ($sessions.Count -gt 0) { throw "試験版を終了してから配布してください: $trialExe" }
        }
        foreach ($role in 'server', 'client') {
            $folder = Join-Path $trialRoot $role
            New-Item -ItemType Directory -Force -Path $folder | Out-Null
            $trialExe = Join-Path $folder 'ruvnc.exe'
            $trialSignature = Join-Path $folder 'ruvnc.exe.sig'
            $trialPublicKey = Join-Path $folder 'update-public.bin'
            Copy-Item -LiteralPath $exe -Destination $trialExe -Force
            Copy-Item -LiteralPath $signature -Destination $trialSignature -Force
            Copy-Item -LiteralPath $publicKey -Destination $trialPublicKey -Force
            Invoke-Checked $trialExe @('update-verify', $trialPublicKey, $trialSignature)
            Write-Host "試験版: $folder"
        }
        return
    }

    Step "配布: $Destination"
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    $Destination = (Resolve-Path -LiteralPath $Destination).ProviderPath
    $destinationExe = Join-Path $Destination 'ruvnc.exe'
    $running = @(Get-RunningRelease $destinationExe)
    if ((Test-Path -LiteralPath $destinationExe -PathType Leaf) -and
        (Get-FileHash -LiteralPath $destinationExe).Hash -ne (Get-FileHash -LiteralPath $exe).Hash) {
        Copy-Item $destinationExe (Join-Path $Destination 'ruvnc.exe.prev') -Force
        Write-Host '既存の ruvnc.exe を ruvnc.exe.prev に退避しました。'
    }
    $files = [ordered]@{
        'ruvnc.exe' = $exe
        'ruvnc.exe.sig' = $signature
        'update-public.bin' = $publicKey
    }
    $previous = @{}
    foreach ($name in $files.Keys) {
        $path = Join-Path $Destination $name
        if (Test-Path -LiteralPath $path -PathType Leaf) {
            $previous[$name] = [System.IO.File]::ReadAllBytes($path)
        }
    }
    $stopped = [System.Collections.Generic.List[object]]::new()
    try {
        foreach ($session in $running) {
            $process = $session.Process
            if ($process.HasExited) { continue }
            if (-not $process.CloseMainWindow() -or -not $process.WaitForExit(5000)) {
                if (-not $process.HasExited) { $process.Kill() }
                if (-not $process.WaitForExit(5000)) {
                    throw "ruvnc.exe (PID $($process.Id)) を停止できませんでした。"
                }
            }
            $stopped.Add($session)
        }
        $destinationSignature = Join-Path $Destination 'ruvnc.exe.sig'
        $destinationPublicKey = Join-Path $Destination 'update-public.bin'
        try {
            foreach ($name in $files.Keys) {
                Copy-Item -LiteralPath $files[$name] -Destination (Join-Path $Destination $name) -Force
            }
            Step '配布先で署名を検証'
            Invoke-Checked $destinationExe @('update-verify', $destinationPublicKey, $destinationSignature)
        }
        catch {
            foreach ($name in $files.Keys) {
                $path = Join-Path $Destination $name
                if ($previous.ContainsKey($name)) {
                    [System.IO.File]::WriteAllBytes($path, $previous[$name])
                }
                elseif (Test-Path -LiteralPath $path -PathType Leaf) {
                    Remove-Item -LiteralPath $path
                }
            }
            throw
        }
    }
    finally {
        Start-PreviousSessions $destinationExe $stopped
        foreach ($session in $running) { $session.Process.Dispose() }
    }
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

    $hash = (Get-FileHash $destinationExe -Algorithm SHA256).Hash
    Write-Host ""
    Write-Host "完了: ruVNC $version ($commit)" -ForegroundColor Green
    Write-Host "  $destinationExe"
    Write-Host "  SHA256 $hash"
}
finally {
    Pop-Location
}
