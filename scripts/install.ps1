# 下载并安装 cowwt。可用环境变量 COWWT_VERSION 指定版本，例如 v0.1.0。
$ErrorActionPreference = 'Stop'

$repo = 'congwa/cowwt'
$root = if ($env:COWWT_HOME) { $env:COWWT_HOME } else { Join-Path $env:LOCALAPPDATA 'cowwt' }
$dir = Join-Path $root 'bin'
$file = 'cowwt-x86_64-pc-windows-msvc.zip'
$base = if ($env:COWWT_VERSION) {
    "https://github.com/$repo/releases/download/$($env:COWWT_VERSION)"
} else {
    "https://github.com/$repo/releases/latest/download"
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    Write-Host "下载 $base/$file"
    Invoke-WebRequest "$base/$file" -OutFile "$tmp\$file" -UseBasicParsing
    Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing

    $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { ($_ -split '\s+')[1] -eq $file }
    if (-not $line) { throw "校验文件中没有 $file" }
    $want = ($line -split '\s+')[0]
    $got = (Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash
    if ($want -ne $got) { throw '校验和不一致，已放弃安装' }

    Expand-Archive "$tmp\$file" -DestinationPath $tmp
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    Move-Item "$tmp\cowwt.exe" (Join-Path $dir 'cowwt.exe') -Force
} finally {
    Remove-Item $tmp -Recurse -Force
}

$exe = Join-Path $dir 'cowwt.exe'
Write-Host "已安装到 $exe"
Write-Host '运行下面的命令启用：'
Write-Host "  & '$exe' setup"
