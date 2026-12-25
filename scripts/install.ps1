# 下载并安装 cowwt。可用环境变量 COWWT_VERSION 指定版本，例如 v0.1.0。
$ErrorActionPreference = 'Stop'

$repo = 'congwa/cowwt'
$lang = if ($env:COWWT_LANG) { $env:COWWT_LANG } else { (Get-UICulture).Name }
# 参数依次为中文、英文。
function Select-Text($zh, $en) { if ($lang -like 'zh*') { $zh } else { $en } }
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
    Write-Host (Select-Text "下载 $base/$file" "Downloading $base/$file")
    Invoke-WebRequest "$base/$file" -OutFile "$tmp\$file" -UseBasicParsing
    Invoke-WebRequest "$base/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing

    $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { ($_ -split '\s+')[1] -eq $file }
    if (-not $line) { throw (Select-Text "校验文件中没有 $file" "No checksum found for $file") }
    $want = ($line -split '\s+')[0]
    $got = (Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash
    if ($want -ne $got) { throw (Select-Text '校验和不一致，已放弃安装' 'Checksum mismatch. Nothing was installed') }

    Expand-Archive "$tmp\$file" -DestinationPath $tmp
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    Move-Item "$tmp\cowwt.exe" (Join-Path $dir 'cowwt.exe') -Force
} finally {
    Remove-Item $tmp -Recurse -Force
}

$exe = Join-Path $dir 'cowwt.exe'
Write-Host (Select-Text "已安装到 $exe" "Installed to $exe")
Write-Host (Select-Text '运行下面的命令启用：' 'Run this command to enable it:')
Write-Host "  & '$exe' setup"
