# 配布用のzipを dist\ に作る。
#
# 普段の cargo build と違い、exeに埋め込まれるソースの場所から、
# このPCのフォルダ名(ユーザー名を含む)を取り除く。
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

# 公開したソースと違うものや、設定の抜けたものを配ってしまわないように、先に確かめる
if ($env:RUSTFLAGS -or $env:CARGO_ENCODED_RUSTFLAGS) { throw 'RUSTFLAGS が設定されていると、このプロジェクトの設定が無視されます' }
$changes = git status --porcelain
if ($LASTEXITCODE -ne 0) { throw 'gitの状態を確認できません' }
if ($changes) { throw "コミットしていない変更があります:`n$($changes -join "`n")" }

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$sources = (Get-ChildItem (Join-Path $cargoHome 'registry\src') -Directory).FullName
$flags = @($sources | ForEach-Object { "--remap-path-prefix=$_=crates" })
$flags += "--remap-path-prefix=$PSScriptRoot=ssd-check"
# ビルド先が設定で変えられていた場合などに、前回の古いexeを詰めてしまわないように消しておく
$exe = 'target\dist\release\ssd-check.exe'
if (Test-Path $exe) { Remove-Item $exe }
$list = ($flags | ForEach-Object { "'$_'" }) -join ','
cargo build --release --locked --target-dir target\dist --config "target.x86_64-pc-windows-msvc.rustflags=[$list]"
if ($LASTEXITCODE -ne 0) { throw 'ビルドに失敗しました' }
if (-not (Test-Path $exe)) { throw "exeが想定の場所にできていません: $exe" }

$bytes = [IO.File]::ReadAllBytes((Resolve-Path $exe))
$text = [Text.Encoding]::GetEncoding(28591).GetString($bytes)
foreach ($word in $env:USERNAME, $env:COMPUTERNAME, $PSScriptRoot) {
    $wide = $word.ToCharArray() -join "`0"
    if ($text.IndexOf($word, [StringComparison]::OrdinalIgnoreCase) -ge 0 -or
        $text.IndexOf($wide, [StringComparison]::OrdinalIgnoreCase) -ge 0) { throw "exeに '$word' が含まれています" }
}

$version = (& $exe --version).Split(' ')[1]
$name = "ssd-check-$version-windows-x64"
New-Item -ItemType Directory -Force dist | Out-Null
$zip = "dist\$name.zip"
$files = @($exe, 'README.md', 'LICENSE', 'THIRD_PARTY_LICENSES.txt')
Compress-Archive -Path $files -DestinationPath $zip -Force
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  $name.zip" | Out-File "$zip.sha256" -Encoding ascii
"$zip`n$hash"
