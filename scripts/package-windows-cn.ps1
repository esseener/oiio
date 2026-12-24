# ============================================================================
# Jcode 桌面端（中文版）Windows 一键构建与双产物封装脚本
#
# 产物（全部输出到 -OutDir，默认 dist/windows-cn）：
#   1. oiio-<Version>-windows-x86_64.zip                  绿色包（OiiO 5 文件结构，与更新器严格对齐）
#   2. SHA256SUMS-windows                                 内置自动更新器校验清单
#   3. latest.json                                        自动更新元数据 {"tag_name":"desktop-v<Version>"}
#   4. build-provenance.json                              构建溯源（oiio/jcode 提交 SHA、jcode.exe --version 输出、引擎来源）
#   5. oiio-<Version>-windows-x86_64-cn-setup.exe         中文轻量安装向导（Inno Setup，另含可选 jcode-weixin-bridge.exe）
#   6. jcode-kernel-windows-x86_64-<Version>.zip          Jcode 内核独立更新包（jcode.exe + 桥 + kernel-manifest.json）
#   7. jcode-latest.json                                  内核通道元数据（tag_name/commit/version/sha256/size…）
#   8. kernel-manifest.json                               内核清单（随安装包 stage 与内核 zip 分发；更新器应用后回写安装目录）
#
# 注意：绿色包仍严格只含 5 个文件（verify-release-package.py 与更新器白名单契约），
# kernel-manifest.json 不进绿色包 zip，而在绿色包生成后拷入安装包 stage，
# 内核独立更新成功后由更新器回写到安装目录；jcode-latest.json 发布时放到
# desktop-latest/ 目录供内核更新器拉取。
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
#   pwsh scripts/package-windows-cn.ps1 -Version 0.8.3-cn.25
#   pwsh scripts/package-windows-cn.ps1 -Version 0.8.3-cn.25 -ReuseEngineZip ..\oiio-0.8.1-windows-x86_64.zip -AllowReuseEngineZip
#   pwsh scripts/package-windows-cn.ps1 -Version 0.8.3-cn.25 -SkipDesktopBuild -SkipInstaller
# 注意：-Version 必须显式传入（或在 desktop-v* 标签 checkout 上运行并由 git tag 派生），
# 禁止回退到 Cargo.toml 的 version（可能静默产出过时版本号的包）。
# -ReuseEngineZip 必须显式加 -AllowReuseEngineZip，或同时提供 -ExpectedJcodeCommit 与
# -ExpectedJcodeVersion 完成校验，否则拒绝执行（避免盲目分发过期/来源不明的引擎二进制）。
# ============================================================================
param(
    [string]$Version,
    [string]$JcodeRepo,
    [string]$OutDir,
    [switch]$SkipDesktopBuild,
    [string]$ReuseEngineZip,
    [switch]$AllowReuseEngineZip,
    [string]$ExpectedJcodeCommit,
    [string]$ExpectedJcodeVersion,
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

function Get-GitValue {
    param([string]$RepoPath, [string[]]$GitArgs)
    if (-not (Get-Command 'git' -ErrorAction SilentlyContinue)) { return $null }
    $output = & git -C $RepoPath @GitArgs 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $output) { return $null }
    return (($output | Select-Object -First 1).ToString().Trim())
}

# ---- 1. 参数与版本 ---------------------------------------------------------
# 版本号必须显式传入，或从当前 checkout 的 desktop-v* 标签派生（仅当 HEAD
# 恰好打有该标签时）；禁止回退 Cargo.toml，也禁止用最近可达标签推断。
if (-not $Version) {
    $tag = Get-GitValue $Root @('describe', '--tags', '--exact-match', '--match', 'desktop-v*', 'HEAD')
    if ($tag) {
        $Version = $tag -replace '^desktop-v', ''
        Write-Host "未传入 -Version，已从 HEAD 的 git 标签派生版本：$tag -> $Version"
    }
}
if (-not $Version) {
    throw '必须显式传入 -Version（或在恰好打有 desktop-v* 标签的 checkout 上运行）。已禁止回退 Cargo.toml 的 version 与最近标签推断，以免静默产出过时版本号（如 0.8.2）的发布包。'
}
$Version = $Version -replace '^desktop-v', '' -replace '^v', ''
if ($Version -notmatch '^\d+\.\d+\.\d+([.-][0-9A-Za-z.-]+)?$') {
    throw "无效的版本号：$Version"
}

# 溯源期望值可由参数或 CI 环境变量（OIIO_JCODE_COMMIT / OIIO_EXPECTED_JCODE_VERSION）给出。
if (-not $ExpectedJcodeCommit) {
    $envCommit = [Environment]::GetEnvironmentVariable('OIIO_JCODE_COMMIT')
    if (-not $envCommit) { $envCommit = [Environment]::GetEnvironmentVariable('JCODE_COMMIT') }
    if ($envCommit) { $ExpectedJcodeCommit = $envCommit.Trim() }
}
if (-not $ExpectedJcodeVersion) {
    $envVersion = [Environment]::GetEnvironmentVariable('OIIO_EXPECTED_JCODE_VERSION')
    if ($envVersion) { $ExpectedJcodeVersion = $envVersion.Trim() }
}
if ($ExpectedJcodeCommit -and $ExpectedJcodeCommit -notmatch '^[0-9a-fA-F]{40}$') {
    throw "ExpectedJcodeCommit 应为完整 40 位提交 SHA，实际：$ExpectedJcodeCommit"
}
if ($ExpectedJcodeCommit) { $ExpectedJcodeCommit = $ExpectedJcodeCommit.ToLowerInvariant() }

if ($ReuseEngineZip -and -not $AllowReuseEngineZip -and -not ($ExpectedJcodeCommit -and $ExpectedJcodeVersion)) {
    throw '使用 -ReuseEngineZip 必须显式加 -AllowReuseEngineZip，或同时提供 -ExpectedJcodeCommit 与 -ExpectedJcodeVersion 完成引擎校验。拒绝盲目复用来源/版本不明的引擎包，以免分发过期的上游二进制。'
}
if ($ReuseEngineZip -and $AllowReuseEngineZip) {
    Write-Warning '已显式允许复用引擎包（-AllowReuseEngineZip）：将运行复用包中的 jcode.exe --version 并写入 build-provenance.json，但复用包本身不携带可验证的 jcode 提交 SHA（除非传入 -ExpectedJcodeCommit 作为调用方声明值）。请确认复用包来源可信且与本次 OiiO 版本匹配。'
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

# ---- 4. 准备引擎三件套（显式授权复用包，或从 jcode 仓编译） ------------------
$engineSource = if ($ReuseEngineZip) { 'reuse-engine-zip' } else { 'jcode-repo-build' }
$jcodeCommit = $null
$jcodeRepoRemote = $null
if ($ReuseEngineZip) {
    if ($ExpectedJcodeCommit) { $jcodeCommit = $ExpectedJcodeCommit; Write-Host "复用引擎声明的 jcode 提交（调用方提供，zip 本身不可验证）：$jcodeCommit" }
    else { $jcodeCommit = 'unverified-reuse-zip' }
} else {
    $jcodeRepoRemote = Get-GitValue $JcodeRepo @('remote', 'get-url', 'origin')
    $jcodeCommit = Get-GitValue $JcodeRepo @('rev-parse', 'HEAD')
    if ($jcodeCommit) { $jcodeCommit = $jcodeCommit.ToLowerInvariant() }
    if ($ExpectedJcodeCommit -and $jcodeCommit -ne $ExpectedJcodeCommit) {
        throw "jcode 仓库提交与期望不一致：repo=$jcodeCommit expected=$ExpectedJcodeCommit（$JcodeRepo）"
    }
    if (-not $jcodeCommit) { Write-Warning "无法从 $JcodeRepo 读取 jcode 提交 SHA，build-provenance.json 将记为 unknown；CI 环境应提供 git 检出的 esseener/jcode。"; $jcodeCommit = 'unknown' }
    if ($jcodeRepoRemote -and $jcodeRepoRemote -notmatch 'esseener/jcode') { Write-Warning "jcode 仓库 origin 不是 esseener/jcode（实际：$jcodeRepoRemote）；已按显式指定的 -JcodeRepo 本地构建并将该 remote 写入溯源，请确认这是有意为之。" }
    Write-Host "jcode 引擎溯源：commit=$jcodeCommit remote=$jcodeRepoRemote"
}
if ($ReuseEngineZip) {
    if (-not (Test-Path -LiteralPath $ReuseEngineZip)) {
        throw "未找到引擎复用包：$ReuseEngineZip"
    }
    Write-Host "[2/5] 从引擎复用包提取 jcode.exe 与 jcode-harness-api-bridge.exe：$ReuseEngineZip（来源模式：$engineSource）"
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

# 运行已暂存的 jcode.exe --version 记录版本输出（复用包路径同样必须通过此项）。
$stagedJcodeExe = Join-Path $stage 'jcode.exe'
$jcodeVersionOutput = (& $stagedJcodeExe --version 2>&1 | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or -not $jcodeVersionOutput) {
    throw "无法从暂存的 jcode.exe 读取版本（jcode.exe --version 失败，退出码 $LASTEXITCODE）：$jcodeVersionOutput"
}
$jcodeVersionLine = @(($jcodeVersionOutput -split "`r?`n") | Where-Object { $_.Trim() } | Select-Object -First 1)[0].Trim()
if ($ExpectedJcodeVersion -and $jcodeVersionOutput -notmatch [regex]::Escape($ExpectedJcodeVersion)) {
    throw "jcode.exe --version 与期望不一致：expected 包含 '$ExpectedJcodeVersion'，实际输出：$jcodeVersionLine"
}
Write-Host "jcode.exe --version：$jcodeVersionLine"
if (-not $ExpectedJcodeVersion -and $engineSource -eq 'reuse-engine-zip') {
    Write-Warning '复用引擎包时未提供 -ExpectedJcodeVersion：仅记录实际输出，不做版本匹配校验。'
}
$oiioCommit = [Environment]::GetEnvironmentVariable('OIIO_COMMIT')
if (-not $oiioCommit) { $oiioCommit = Get-GitValue $Root @('rev-parse', 'HEAD') }
if (-not $oiioCommit) { $oiioCommit = 'unknown' }
$oiioCommit = $oiioCommit.Trim().ToLowerInvariant()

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

# ---- 5b. Jcode 内核独立通道：内核 zip + kernel-manifest.json + jcode-latest.json ----
# 内核元数据要求可信 commit（7-40 位十六进制且含数字）：优先溯源 SHA，
# 其次从 jcode.exe --version 输出中提取；都没有则报错，绝不产出无效元数据。
$kernelCommit = $null
if ($jcodeCommit -match '^[0-9a-fA-F]{7,40}$' -and $jcodeCommit -match '\d') { $kernelCommit = $jcodeCommit.ToLowerInvariant() }
if (-not $kernelCommit) {
    $commitMatch = [regex]::Match($jcodeVersionOutput, '\b[0-9a-fA-F]{7,40}\b')
    if ($commitMatch.Success -and $commitMatch.Value -match '\d') { $kernelCommit = $commitMatch.Value.ToLowerInvariant() }
}
if (-not $kernelCommit) {
    throw "无法确定 jcode 内核提交 SHA（溯源=$jcodeCommit，--version=$jcodeVersionLine）：内核元数据要求可信 commit，拒绝生成 jcode-latest.json。请在 esseener/jcode 锁定提交上构建，或传入 -ExpectedJcodeCommit。"
}
$kernelVersionMatch = [regex]::Match($jcodeVersionLine, '\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?')
$kernelVersion = if ($kernelVersionMatch.Success) { $kernelVersionMatch.Value } else { $Version }
$kernelAssetName = "jcode-kernel-windows-$Arch-$Version.zip"
$kernelStageName = "jcode-kernel-windows-$Arch-$Version"
$kernelStage = Join-Path $OutDir $kernelStageName
if (Test-Path -LiteralPath $kernelStage) { Remove-Item -LiteralPath $kernelStage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $kernelStage | Out-Null
Copy-Item -LiteralPath (Join-Path $stage 'jcode.exe') -Destination (Join-Path $kernelStage 'jcode.exe')
Copy-Item -LiteralPath (Join-Path $stage 'jcode-harness-api-bridge.exe') -Destination (Join-Path $kernelStage 'jcode-harness-api-bridge.exe')
# 两趟打包：zip 内的 kernel-manifest.json 不可能自包含本 zip 的最终哈希，
# 故先打无清单 zip 得到中间哈希写入内层清单再重打；权威校验值以最后一个
# zip 的哈希为准，写入 jcode-latest.json 与 OutDir 的 kernel-manifest.json
# （更新器下载后也以远端元数据重写安装目录清单，内层哈希不参与校验）。
$kernelZipPath = Join-Path $OutDir $kernelAssetName
if (Test-Path -LiteralPath $kernelZipPath) { Remove-Item -LiteralPath $kernelZipPath -Force }
Compress-Archive -LiteralPath $kernelStage -DestinationPath $kernelZipPath -CompressionLevel Optimal
$kernelZipHash = (Get-FileHash -LiteralPath $kernelZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$kernelZipSize = (Get-Item -LiteralPath $kernelZipPath).Length
$kernelInfo = [ordered]@{
    tag_name = "desktop-v$Version"
    oiio_version = $Version
    version = $kernelVersion
    commit = $kernelCommit
    protocol_version = '1'
    asset_name = $kernelAssetName
    download_url = "https://github.com/esseener/oiio/releases/download/desktop-v$Version/$kernelAssetName"
    sha256 = $kernelZipHash
    size = $kernelZipSize
}
$kernelManifestPath = Join-Path $OutDir 'kernel-manifest.json'
[System.IO.File]::WriteAllText($kernelManifestPath, (($kernelInfo | ConvertTo-Json -Depth 5) + "`n"), $Utf8NoBom)
Copy-Item -LiteralPath $kernelManifestPath -Destination (Join-Path $kernelStage 'kernel-manifest.json')
Remove-Item -LiteralPath $kernelZipPath -Force
Compress-Archive -LiteralPath $kernelStage -DestinationPath $kernelZipPath -CompressionLevel Optimal
$kernelZipHash = (Get-FileHash -LiteralPath $kernelZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$kernelZipSize = (Get-Item -LiteralPath $kernelZipPath).Length
$kernelInfo.sha256 = $kernelZipHash
$kernelInfo.size = $kernelZipSize
$kernelInfoJson = ($kernelInfo | ConvertTo-Json -Depth 5) + "`n"
[System.IO.File]::WriteAllText($kernelManifestPath, $kernelInfoJson, $Utf8NoBom)
Copy-Item -LiteralPath $kernelManifestPath -Destination (Join-Path $kernelStage 'kernel-manifest.json') -Force
$jcodeLatestPath = Join-Path $OutDir 'jcode-latest.json'
[System.IO.File]::WriteAllText($jcodeLatestPath, $kernelInfoJson, $Utf8NoBom)
# SHA256SUMS-windows 同时覆盖 OiiO 绿色包与内核 zip（更新器按文件名取行）。
[System.IO.File]::WriteAllText($sumsPath, "$zipHash  $zipName`n$kernelZipHash  $kernelAssetName`n", $Utf8NoBom)
Write-Host "内核通道：$kernelAssetName（commit=$kernelCommit version=$kernelVersion sha256=$kernelZipHash）"
Write-Host "内核元数据：$jcodeLatestPath；清单：$kernelManifestPath"

$provenancePath = Join-Path $OutDir 'build-provenance.json'
$provenance = [ordered]@{
    oiio_version = $Version
    oiio_commit = $oiioCommit
    jcode_commit = $jcodeCommit
    jcode_requested_commit = $ExpectedJcodeCommit
    jcode_version_output = $jcodeVersionLine
    jcode_expected_version = $ExpectedJcodeVersion
    jcode_repo_remote = $jcodeRepoRemote
    engine_source = $engineSource
    reuse_engine_zip = $(if ($ReuseEngineZip) { $ReuseEngineZip } else { $null })
    target = $Target
    zip_name = $zipName
    zip_sha256 = $zipHash
    kernel_asset_name = $kernelAssetName
    kernel_zip_sha256 = $kernelZipHash
    kernel_commit = $kernelCommit
    kernel_version = $kernelVersion
}
[System.IO.File]::WriteAllText($provenancePath, (($provenance | ConvertTo-Json -Depth 5) + "`n"), $Utf8NoBom)
Write-Host "构建溯源：$provenancePath（oiio=$oiioCommit jcode=$jcodeCommit engine_source=$engineSource）"

# ---- 6. Inno Setup 中文安装包 ---------------------------------------------
$setupName = "oiio-$Version-windows-$Arch-cn-setup.exe"
$setupPath = Join-Path $OutDir $setupName
if (-not $SkipInstaller) {
    # 安装包 stage 携带内核清单：安装后本地内核版本探测可直接读清单。
    Copy-Item -LiteralPath $kernelManifestPath -Destination (Join-Path $stage 'kernel-manifest.json') -Force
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
Write-Host ("内核 zip  ：{0}（{1}）" -f $kernelZipPath, (Format-Mb $kernelZipPath))
Write-Host ("jcode-latest.json：{0}（{1}）" -f $jcodeLatestPath, (Format-Mb $jcodeLatestPath))
Write-Host ("内核清单  ：{0}（{1}）" -f $kernelManifestPath, (Format-Mb $kernelManifestPath))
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
Write-Host ("内核更新  ：tag_name = desktop-v{0}，commit = {1}，sha256 = {2}" -f $Version, $kernelCommit, $kernelZipHash)
Write-Host ("构建溯源  ：{0}" -f $provenancePath)
Write-Host ("OiiO 提交 ：{0}" -f $oiioCommit)
Write-Host ("jcode 提交：{0}（来源：{1}）" -f $jcodeCommit, $engineSource)
Write-Host ("jcode 版本：{0}" -f $jcodeVersionLine)
