# Run only on disposable GitHub Windows runners. Test both a fresh install and
# an in-place repair with the same command line used by the update helper.
param(
    [Parameter(Mandatory)][string]$Tag,
    [Parameter(Mandatory)][ValidateSet('CurrentUser','AllUsers')][string]$Scope
)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:SAVFOX_RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Installer smoke tests require a disposable GitHub-hosted runner.'
}
$stem = "savfox-desktop-$Tag-windows-x86_64-msvc"
$setup = (Resolve-Path "$stem-setup.exe").Path
$manifest = Get-Content -Raw savfox-desktop-windows-manifest.json | ConvertFrom-Json
foreach ($package in $manifest.packages) {
    if ((Get-FileHash -LiteralPath $package.name).Hash -ne $package.sha256 -or
        (Get-Item -LiteralPath $package.name).Length -ne $package.size) { throw 'Package mismatch' }
}
if ($Scope -eq 'AllUsers') {
    $base = [Environment]::GetFolderPath('ProgramFiles')
    $hive = 'HKLM:'
    $marker = 'savfox-all-users'
} else {
    $base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs'
    $hive = 'HKCU:'
    $marker = 'savfox-current-user'
}
$dir = Join-Path $base 'Savfox Desktop'
$key = Join-Path $hive 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{C20A6DBA-3741-44E4-B4BB-F11D97320992}_is1'
if ((Test-Path -LiteralPath $dir) -or (Test-Path -LiteralPath $key)) {
    throw 'Refusing to touch an existing Savfox installation'
}
$reference = Join-Path $env:RUNNER_TEMP "desktop-$Scope"
Expand-Archive -LiteralPath "$stem.zip" -DestinationPath $reference
$silent = @('/VERYSILENT','/SP-','/NORESTART','/NORESTARTAPPLICATIONS','/SUPPRESSMSGBOXES')
try {
    foreach ($pass in 1,2) {
        $arguments = @("/$Scope") + $silent
        if ($pass -eq 2) {
            foreach ($file in 'savfox-desktop.exe','savfox-gateway.exe') {
                Set-Content -LiteralPath (Join-Path $dir $file) -Value 'old version fixture'
            }
            $arguments += ('/DIR="{0}"' -f $dir)
        }
        $result = Start-Process -FilePath $setup -ArgumentList $arguments -WindowStyle Hidden -Wait -PassThru
        if ($result.ExitCode -ne 0) { throw "Setup failed ($($result.ExitCode))" }
        if (-not (Test-Path -LiteralPath "$dir/$marker")) { throw 'Wrong install scope' }
        if ((Get-ItemProperty -LiteralPath $key).DisplayVersion -ne $Tag.Substring(1)) { throw 'Wrong registered version' }
        foreach ($file in 'savfox-desktop.exe','savfox-gateway.exe') {
            if ((Get-FileHash "$dir/$file").Hash -ne (Get-FileHash "$reference/$file").Hash) {
                throw "Installer did not replace $file"
            }
        }
        $check = Start-Process -FilePath "$dir/savfox-desktop.exe" -ArgumentList @('--check-version',$Tag) -WindowStyle Hidden -Wait -PassThru
        if ($check.ExitCode -ne 0) { throw 'Desktop version differs from tag' }
    }
} finally {
    if (Test-Path -LiteralPath "$dir/unins000.exe") {
        $uninstall = Start-Process -FilePath "$dir/unins000.exe" -ArgumentList $silent -WindowStyle Hidden -Wait -PassThru
        if ($uninstall.ExitCode -ne 0) { throw 'Uninstall failed' }
    }
}
if ((Test-Path -LiteralPath $dir) -or (Test-Path -LiteralPath $key)) { throw 'Incomplete uninstall' }
