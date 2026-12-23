# ============================================================================
# Jcode 桌面端（中文版）Windows 一键构建与双产物封装脚本
#
# 产物（全部输出到 -OutDir，默认 dist/windows-cn）：
#   1. oiio-<Version>-windows-x86_64.zip                  绿色包（OiiO 5 文件结构，与更新器严格对齐）
#   2. SHA256SUMS-windows                                 内置自动更新器校验清单
#   3. latest.json                                        自动更新元数据 {"tag_name":"desktop-v<Version>"}
#   4. oiio-<Version>-windows-x86_64-cn-setup.exe         中文轻量安装向导（Inno Setup，另含可选 jcode-weixin-bridge.exe）
#
# 注意：绿色包严格只含 5 个文件（OiiO.exe、OiiO.exe.manifest、OiiO.png、
# jcode.exe、jcode-harness-api-bridge.exe），绝不包含 jcode-weixin-bridge.exe；
# verify-release-package.py 与 jcode-desktop-updater 的 Windows 文件清单与此一致
#（更新器另行接受可选的 jcode-weixin-bridge.exe，安装向导产物可携带它）。
# 发布通道：https://github.com/esseener/oiio/releases （tag 为 desktop-v<Version>，
# 资产即本脚本的 oiio-<Version>-windows-x86_64.zip 与 SHA256SUMS-windows，
# latest.json 发布时放到 desktop-latest/ 目录供更新器拉取）。
# 可选的 jcode-weixin-bridge.exe 只通过 /DWeixinBridgeExe 传入安装向导。
#
# 用法示例：
#   pwsh scripts/package-windows-cn.ps1
#   pwsh scripts/package-windows-cn.ps1 -ReuseEngineZip ..\oiio-0.8.1-windows-x86_64.zip
#   pwsh scripts/package-windows-cn.ps1 -SkipDesktopBuild -SkipInstaller
# ============================================================================
param(
    [string]$Version,
    [string]$JcodeRepo,
    [string]$OutDir,
    [switch]$SkipDesktopBuild,
    [string]$ReuseEngineZip,
    [switch]$SkipInstaller
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }

$Root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Target = 'x86_64-pc-windows-msvc'
$Arch = 'x86_64'
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Resolve-UnderRoot {
    param([string]$PathValue)
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return [System.IO.Path]::GetFullPath($PathValue)
    }
    return [System.IO.Path]::GetFullPath((Join-Path $Root $PathValue))
}

function Find-Iscc {
    $command = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    $candidates = @()
    if (${env:ProgramFiles(x86)}) { $candidates += (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe') }
    if ($env:ProgramFiles) { $candidates += (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe') }
    if ($env:LOCALAPPDATA) { $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe') }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) { return $candidate }
    }
    return $null
}

function Format-Mb {
    param([string]$PathValue)
    $bytes = (Get-Item -LiteralPath $PathValue).Length
    return ('{0:F2} MB' -f ($bytes / 1MB))
}

# ---- 1. 参数与版本 ---------------------------------------------------------
if (-not $Version) {
    $cargoText = Get-Content -LiteralPath (Join-Path $Root 'Cargo.toml') -Raw -Encoding UTF8
    $match = [regex]::Match($cargoText, '(?m)^\s*version\s*=\s*"([^"]+)"')
    if (-not $match.Success) { throw '无法从 Cargo.toml 读取 version' }
    $Version = $match.Groups[1].Value
}
$Version = $Version -replace '^desktop-v', '' -replace '^v', ''
if ($Version -notmatch '^\d+\.\d+\.\d+([.-][0-9A-Za-z.-]+)?$') {
    throw "无效的版本号：$Version"
}

if (-not $OutDir) { $OutDir = 'dist/windows-cn' }
$OutDir = Resolve-UnderRoot $OutDir
if (-not $JcodeRepo) { $JcodeRepo = '../jcode' }
$JcodeRepo = Resolve-UnderRoot $JcodeRepo

if ($ReuseEngineZip) { $ReuseEngineZip = Resolve-UnderRoot $ReuseEngineZip }

# 原生 Windows 构建必须关闭仅适用于 POSIX 的 rustc wrapper，并注入发行版本号。
# 版本注入链路：本脚本把 -Version 写入 $env:JCODE_DESKTOP_VERSION 后再 cargo build；
# crates/jcode-desktop-ui/build.rs 读取该变量（explicit 版本优先于 Cargo.toml），
# 输出 cargo:rustc-env=JCODE_DESKTOP_VERSION=<Version>，最终由
# update_entry::RELEASE_VERSION = env!("JCODE_DESKTOP_VERSION") 编进 OiiO.exe。
# 因此 -Version '0.8.3-cn.25' 时 OiiO.exe 内嵌 RELEASE_VERSION 正是 0.8.3-cn.25，
# 与 latest.json 的 tag_name（desktop-v0.8.3-cn.25）及 zip 名中的版本三者一致。
# 注意：-SkipDesktopBuild 时不会重新注入，复用的必须是已用目标版本构建的二进制。
$env:CARGO_BUILD_RUSTC_WRAPPER = ''
$env:JCODE_DESKTOP_VERSION = $Version

Write-Host "Jcode 桌面端（中文版）打包：版本 $Version，目标 $Target"
Write-Host "输出目录：$OutDir"

# ---- 2. 检查 / 编译桌面端 --------------------------------------------------
$desktopManifest = Join-Path $Root 'Cargo.toml'
$weixinBridgeExe = Join-Path $Root "target/$Target/release/jcode-weixin-bridge.exe"
if (-not $SkipDesktopBuild) {
    if (-not (Get-Command 'cargo' -ErrorAction SilentlyContinue)) { throw '未找到 cargo，请先安装 Rust 工具链' }
    Write-Host "[1/5] 编译 jcode-desktop (release, $Target)..."
    & cargo build --config "build.rustc-wrapper=''" --manifest-path $desktopManifest --release --target $Target --bin jcode-desktop
    if ($LASTEXITCODE -ne 0) { throw "jcode-desktop 编译失败（退出码 $LASTEXITCODE）" }
    Write-Host "[1/5] 编译 jcode-weixin-bridge (release, $Target)..."
    & cargo build --config "build.rustc-wrapper=''" --manifest-path $desktopManifest --release --target $Target -p jcode-weixin-bridge --bin jcode-weixin-bridge
    if ($LASTEXITCODE -ne 0) { throw "jcode-weixin-bridge 编译失败（退出码 $LASTEXITCODE）" }
} else {
    Write-Host '[1/5] 跳过桌面端与微信桥编译（-SkipDesktopBuild）'
}
$desktopExe = Join-Path $Root "target/$Target/release/jcode-desktop.exe"
if (-not (Test-Path -LiteralPath $desktopExe)) {
    throw "未找到 jcode-desktop.exe：$desktopExe。请去掉 -SkipDesktopBuild 重新编译。"
}
$weixinBridgePresent = Test-Path -LiteralPath $weixinBridgeExe
if (-not $weixinBridgePresent) {
    if (-not $SkipDesktopBuild) {
        throw "未找到 jcode-weixin-bridge.exe：$weixinBridgeExe"
    }
    Write-Warning "未找到 jcode-weixin-bridge.exe：$weixinBridgeExe；安装包将不包含微信桥（去掉 -SkipDesktopBuild 重新编译即可包含）。"
}

# ---- 3. 准备 staging（严格保持 5 文件目录结构；不含微信桥） ------------------
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$stageName = "oiio-$Version-windows-$Arch"
$stage = Join-Path $OutDir $stageName
if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item -LiteralPath $desktopExe -Destination (Join-Path $stage 'OiiO.exe')
Copy-Item -LiteralPath (Join-Path $Root 'packaging/windows/jcode-desktop.exe.manifest') -Destination (Join-Path $stage 'OiiO.exe.manifest')
Copy-Item -LiteralPath (Join-Path $Root 'assets/app-icon/icon-1024.png') -Destination (Join-Path $stage 'OiiO.png')

# ---- 4. 准备引擎三件套（复用官方 zip 或从 jcode 仓编译） ------------------
if ($ReuseEngineZip) {
    if (-not (Test-Path -LiteralPath $ReuseEngineZip)) {
        throw "未找到引擎复用包：$ReuseEngineZip"
    }
    Write-Host "[2/5] 从官方包复用 jcode.exe 与 jcode-harness-api-bridge.exe：$ReuseEngineZip"
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zipHandle = [System.IO.Compression.ZipFile]::OpenRead($ReuseEngineZip)
    try {
        foreach ($entryName in @('jcode.exe', 'jcode-harness-api-bridge.exe')) {
            $entries = @($zipHandle.Entries | Where-Object { $_.Name -eq $entryName })
            if ($entries.Count -ne 1) {
                throw "复用包中应当恰好包含 1 个 $entryName，实际找到 $($entries.Count) 个：$ReuseEngineZip"
            }
            $destination = Join-Path $stage $entryName
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $destination, $true)
        }
    } finally {
        $zipHandle.Dispose()
    }
} else {
    if (-not (Test-Path -LiteralPath (Join-Path $JcodeRepo 'Cargo.toml'))) {
        throw "未找到 jcode 引擎仓库：$JcodeRepo（可用 -JcodeRepo 指定，或用 -ReuseEngineZip 复用官方包）"
    }
    if (-not (Get-Command 'cargo' -ErrorAction SilentlyContinue)) { throw '未找到 cargo，请先安装 Rust 工具链' }
    $engineManifest = Join-Path $JcodeRepo 'Cargo.toml'
    Write-Host "[2/5] 编译 jcode CLI (release-lto, $Target)..."
    & cargo build --config "build.rustc-wrapper=''" --manifest-path $engineManifest --profile release-lto --target $Target --bin jcode
    if ($LASTEXITCODE -ne 0) { throw "jcode 编译失败（退出码 $LASTEXITCODE）" }
    Write-Host "[2/5] 编译 jcode-harness-api-bridge (release-lto, $Target)..."
    & cargo build --config "build.rustc-wrapper=''" --manifest-path $engineManifest --profile release-lto --target $Target --package jcode-harness-api-server --bin jcode-harness-api-bridge
    if ($LASTEXITCODE -ne 0) { throw "jcode-harness-api-bridge 编译失败（退出码 $LASTEXITCODE）" }
    $engineOut = Join-Path $JcodeRepo "target/$Target/release-lto"
    foreach ($engineFile in @('jcode.exe', 'jcode-harness-api-bridge.exe')) {
        $sourcePath = Join-Path $engineOut $engineFile
        if (-not (Test-Path -LiteralPath $sourcePath)) { throw "未找到引擎产物：$sourcePath" }
        Copy-Item -LiteralPath $sourcePath -Destination (Join-Path $stage $engineFile)
    }
}

$expectedFiles = @('OiiO.png', 'OiiO.exe', 'OiiO.exe.manifest', 'jcode-harness-api-bridge.exe', 'jcode.exe')
$actualFiles = @(Get-ChildItem -LiteralPath $stage -File | ForEach-Object { $_.Name } | Sort-Object)
if ($actualFiles.Count -ne $expectedFiles.Count -or (Compare-Object $actualFiles $expectedFiles)) {
    throw "staging 文件集不符合 5 文件结构：$($actualFiles -join ', ')"
}

# ---- 5. 绿色包 zip + 校验 + 自动更新元数据 ---------------------------------
Write-Host '[3/5] 生成绿色包并校验...'
$zipName = "oiio-$Version-windows-$Arch.zip"
$zipPath = Join-Path $OutDir $zipName
if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
Compress-Archive -LiteralPath $stage -DestinationPath $zipPath -CompressionLevel Optimal

& python (Join-Path $Root 'scripts/verify-release-package.py') --target $Target $zipPath
if ($LASTEXITCODE -ne 0) { throw "绿色包校验失败：verify-release-package.py（退出码 $LASTEXITCODE）" }

$zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$sumsPath = Join-Path $OutDir 'SHA256SUMS-windows'
[System.IO.File]::WriteAllText($sumsPath, "$zipHash  $zipName`n", $Utf8NoBom)

$latestPath = Join-Path $OutDir 'latest.json'
$latestJson = '{"tag_name":"desktop-v' + $Version + '"}' + "`n"
[System.IO.File]::WriteAllText($latestPath, $latestJson, $Utf8NoBom)

# ---- 6. Inno Setup 中文安装包 ---------------------------------------------
$setupName = "oiio-$Version-windows-$Arch-cn-setup.exe"
$setupPath = Join-Path $OutDir $setupName
if (-not $SkipInstaller) {
    Write-Host '[4/5] 编译 Inno Setup 中文安装包（lzma2/ultra64，耗时约 1-2 分钟）...'
    $iscc = Find-Iscc
    if (-not $iscc) {
        throw '未找到 ISCC.exe（Inno Setup 6）。请安装 Inno Setup 6 后重试，或加 -SkipInstaller 跳过安装包。'
    }
    $verMatch = [regex]::Match($Version, '^(\d+)\.(\d+)\.(\d+)')
    $numericVersion = "$($verMatch.Groups[1].Value).$($verMatch.Groups[2].Value).$($verMatch.Groups[3].Value).0"
    if (Test-Path -LiteralPath $setupPath) { Remove-Item -LiteralPath $setupPath -Force }
    $issPath = Join-Path $Root 'packaging/windows/jcode-cn.iss'
    $isccArgs = @(
        "/DAppVersion=$Version",
        "/DNumericVersion=$numericVersion",
        "/DSourceDir=$stage",
        "/DOutputDir=$OutDir",
        "/DOutputBaseFilename=$($setupName -replace '\.exe$', '')"
    )
    if ($weixinBridgePresent) {
        $isccArgs += "/DWeixinBridgeExe=$weixinBridgeExe"
    }
    & $iscc @isccArgs $issPath
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup 编译失败（退出码 $LASTEXITCODE）" }
    if (-not (Test-Path -LiteralPath $setupPath)) { throw "未生成安装包：$setupPath" }
} else {
    Write-Host '[4/5] 跳过 Inno Setup 安装包（-SkipInstaller）'
}

# ---- 7. 汇总 ---------------------------------------------------------------
Write-Host ''
Write-Host '[5/5] ===== 打包完成 ====='
Write-Host ("绿色包    ：{0}（{1}）" -f $zipPath, (Format-Mb $zipPath))
Write-Host ("SHA256SUM ：{0}（{1}）" -f $sumsPath, (Format-Mb $sumsPath))
Write-Host ("latest.json：{0}（{1}）" -f $latestPath, (Format-Mb $latestPath))
if ($weixinBridgePresent) {
    Write-Host ("微信桥    ：{0}（{1}）" -f $weixinBridgeExe, (Format-Mb $weixinBridgeExe))
} else {
    Write-Host '微信桥    ：未包含（缺少 jcode-weixin-bridge.exe）'
}
if (Test-Path -LiteralPath $setupPath) {
    Write-Host ("安装包    ：{0}（{1}）" -f $setupPath, (Format-Mb $setupPath))
} else {
    Write-Host '安装包    ：已跳过'
}
Write-Host ("绿色包校验：通过（verify-release-package.py --target {0}）" -f $Target)
Write-Host ("SHA256    ：{0}  {1}" -f $zipHash, $zipName)
Write-Host ("自动更新  ：tag_name = desktop-v{0}" -f $Version)
