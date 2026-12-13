<#
  构建 Aria 的 Windows 安装包(NSIS,固实 LZMA 压缩)。

  用法:
    powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
    powershell ... -SkipBuild          只打包,不重新编译(exe 需已存在)
    powershell ... -Nsis "D:\nsis\makensis.exe"   手动指定 makensis 路径

  makensis 默认自动查找:PATH → 常见安装目录 → NSIS 注册表项。

  产物:dist\aria-<版本>-win64-setup.exe
#>
param(
    [switch]$SkipBuild,
    [string]$Nsis = ""
)

$ErrorActionPreference = "Stop"

# PowerShell 5.1 在 Stop 下会把 native 程序写到 stderr 的内容(哪怕只是 warning)
# 当成终止错误;跑外部命令时临时放宽,只认退出码。
function Invoke-External {
    param([scriptblock]$Command)
    $prev = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        & $Command 2>&1 | ForEach-Object { Write-Host $_ }
        return $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $prev
    }
}

# 查找 makensis。以前写死 C:\Program Files (x86)\NSIS,一旦 NSIS 装在
# 64 位的 Program Files、绿色版解压到 D:、或者只在 PATH 里,就会直接
# 报「找不到 makensis」——这是脚本"无法用"的常见原因。
function Resolve-Makensis {
    param([string]$Explicit)

    if ($Explicit) {
        if (-not (Test-Path $Explicit)) { throw "指定的 makensis 不存在: $Explicit" }
        return (Resolve-Path $Explicit).Path
    }

    $onPath = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }

    $candidates = @(
        "${env:ProgramFiles(x86)}\NSIS\makensis.exe"
        "$env:ProgramFiles\NSIS\makensis.exe"
        "$env:LOCALAPPDATA\Programs\NSIS\makensis.exe"
        "D:\Program Files\NSIS\makensis.exe"
        "D:\NSIS\makensis.exe"
    )
    foreach ($p in $candidates) {
        if ($p -and (Test-Path $p)) { return (Resolve-Path $p).Path }
    }

    # NSIS 安装器会往注册表写自己的安装目录(默认值)
    foreach ($key in @("HKLM:\SOFTWARE\WOW6432Node\NSIS", "HKLM:\SOFTWARE\NSIS", "HKCU:\Software\NSIS")) {
        try {
            $dir = (Get-Item -Path $key -ErrorAction Stop).GetValue("")
            if ($dir) {
                $exe = Join-Path $dir "makensis.exe"
                if (Test-Path $exe) { return (Resolve-Path $exe).Path }
            }
        }
        catch { }
    }

    throw "找不到 makensis:先装 NSIS(winget install NSIS.NSIS),或用 -Nsis 指定 makensis.exe 的路径。"
}

# 覆盖旧安装包时文件可能正被杀软/资源管理器预览占用,重试几次再放弃。
function Remove-StaleOutput {
    param([string]$Path)
    for ($i = 0; $i -lt 10; $i++) {
        if (-not (Test-Path $Path)) { return }
        try {
            Remove-Item -LiteralPath $Path -Force -ErrorAction Stop
            return
        }
        catch {
            Start-Sleep -Milliseconds 300
        }
    }
    throw "无法覆盖 $Path(可能被占用:关掉资源管理器预览/杀软扫描后再试)"
}

$makensis = Resolve-Makensis $Nsis
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path

# 版本号只从 Cargo.toml 读,和程序内「关于」显示的保持一致
$m = Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^\s*version\s*=\s*"([^"]+)"' -Encoding utf8 | Select-Object -First 1
if (-not $m) { throw "Cargo.toml 里读不到 version" }
$ver = $m.Matches[0].Groups[1].Value

if (-not $SkipBuild) {
    Write-Host "==> cargo build --release" -ForegroundColor Cyan
    $code = Invoke-External { cargo build --release --manifest-path (Join-Path $root "Cargo.toml") }
    if ($code -ne 0) {
        throw "cargo build --release 失败(退出码 $code)。先单独跑一次 cargo build --release 看完整错误,再回来打包。"
    }
}

$exe = Join-Path $root "target\release\aria.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe(先 cargo build --release,或者去掉 -SkipBuild 让脚本自己编译)" }

$dist = Join-Path $root "dist"
New-Item -ItemType Directory -Force -Path $dist | Out-Null

$out = Join-Path $dist "aria-$ver-win64-setup.exe"
Remove-StaleOutput $out

Write-Host "==> makensis (v$ver)" -ForegroundColor Cyan
Write-Host "    $makensis"
$code = Invoke-External {
    & $makensis "/DAPPVERSION=$ver" "/DROOT=$root" "/DOUTDIR=$dist" "/INPUTCHARSET" "UTF8" (Join-Path $PSScriptRoot "aria.nsi")
}
if ($code -ne 0) { throw "makensis 失败(退出码 $code)" }

$size = (Get-Item $out).Length
$sha = (Get-FileHash -LiteralPath $out -Algorithm SHA256).Hash
Write-Host ""
Write-Host ("==> 完成: {0}" -f $out) -ForegroundColor Green
Write-Host ("    大小: {0:N1} MB" -f ($size / 1MB))
Write-Host ("    SHA256: {0}" -f $sha)
