param([Parameter(Mandatory)][string]$Tag, [Parameter(Mandatory)][string]$Commit)
$ErrorActionPreference = 'Stop'
if ($Tag -notmatch '^v(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.-]+)?$') { throw 'Invalid release tag' }
$fileVersion = "$($Matches[1]).0"
$version = $Tag.Substring(1)
$target = 'x86_64-pc-windows-msvc'
$stem = "savfox-desktop-$Tag-windows-x86_64-msvc"
$metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
$stage = Join-Path $metadata.target_directory "$target/release"
Set-Content -LiteralPath "$stage/scope.txt" -Value "Savfox Desktop $Tag"
$compiler = (Get-Command ISCC.exe -ErrorAction Stop).Source
& $compiler "/DStage=$stage" "/DAppVersion=$version" "/DFileVersion=$fileVersion" "/O$PWD" "/F$stem-setup" "$PSScriptRoot/../packaging/windows/savfox.iss"
if ($LASTEXITCODE -ne 0) { throw 'Inno Setup failed' }
$packages = foreach ($kind in 'portable','installer') {
    $name = if ($kind -eq 'installer') { "$stem-setup.exe" } else { "$stem.zip" }
    $hash = (Get-FileHash -LiteralPath $name -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $name" | Set-Content -LiteralPath "$name.sha256" -Encoding ascii
    @{ platform='windows-amd64'; target=$target; kind=$kind; name=$name
       size=(Get-Item -LiteralPath $name).Length; sha256=$hash }
}
@{ schema=1; version=$version; commit=$Commit; packages=$packages } |
    ConvertTo-Json -Depth 4 | Set-Content -LiteralPath 'savfox-desktop-windows-manifest.json' -Encoding utf8NoBOM
