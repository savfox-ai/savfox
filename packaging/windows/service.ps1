# Installed in the protected, machine-wide application directory only.
param(
    [ValidateSet('Install','Remove','Start','Stop','Suspend','Resume')][string]$Action,
    [ValidateRange(1024,65535)][int]$Port = 18881,
    [ValidateSet(0,1)][int]$Lan = 0,
    [ValidateSet(0,1)][int]$Recover = 1,
    [string]$OwnerSid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
)
$ErrorActionPreference = 'Stop'
$name = 'SavfoxGateway'
$account = "NT SERVICE\$name"
$root = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'Savfox Desktop'
if ($PSScriptRoot -ne $root) { throw 'Expected machine-wide installation' }
$exe = Join-Path $root 'savfox-desktop.exe'
$image = '"' + $exe + '" --windows-service'
$data = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) $name
$resume = Join-Path $root 'restart-service'
$key = "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
if (Test-Path $key) {
    if ((Get-ItemProperty $key).ImagePath -ne $image) { throw 'Unexpected service image' }
} elseif ($Action -ne 'Install') {
    return
}
function Stop-GatewayService {
    $service = Get-Service $name
    if ($service.Status -ne 'Stopped') {
        Stop-Service $name -ErrorAction Stop
        $service.WaitForStatus('Stopped',[timespan]::FromSeconds(30))
    }
}
function Start-GatewayService {
    Start-Service $name
    (Get-Service $name).WaitForStatus('Running',[timespan]::FromSeconds(75))
}
function Invoke-ServiceCommand {
    & "$env:SystemRoot\System32\sc.exe" @args
    if ($LASTEXITCODE -ne 0) { throw "SCM error $LASTEXITCODE" }
}
switch ($Action) {
    'Start' { Start-GatewayService }
    'Stop' { Stop-GatewayService }
    'Suspend' {
        if (Test-Path $resume) { Remove-Item -LiteralPath $resume }
        if ((Get-Service $name).Status -in 'Running','StartPending') {
            Set-Content $resume 'running'
        }
        Stop-GatewayService
    }
    'Resume' {
        if (Test-Path $resume) {
            Start-GatewayService
            Remove-Item -LiteralPath $resume
        }
    }
    'Remove' {
        Stop-GatewayService
        Invoke-ServiceCommand delete $name
        if (Test-Path $resume) { Remove-Item -LiteralPath $resume }
    }
    'Install' {
        if (Test-Path $key) { throw 'Already installed' }
        $sid = [Security.Principal.SecurityIdentifier]::new($OwnerSid)
        $admins = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
        if (Test-Path $data) {
            $acl = Get-Acl $data
            if ((Get-Item $data).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
                $acl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $admins -or
                !$acl.AreAccessRulesProtected -or !(Test-Path "$data\owner-$sid")) {
                throw 'Existing service data does not belong to this installation user'
            }
        } else {
            $acl = [Security.AccessControl.DirectorySecurity]::new()
            $acl.SetAccessRuleProtection($true,$false)
            $acl.SetOwner($admins)
            foreach ($principal in $admins,[Security.Principal.SecurityIdentifier]::new('S-1-5-18'),$sid) {
                $rights = if ($principal -eq $sid) {'ReadAndExecute'} else {'FullControl'}
                $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($principal,$rights,'ContainerInherit,ObjectInherit','None','Allow'))
            }
            # Fail if another process pre-created the directory.
            $createdDir = [IO.Directory]::CreateDirectory($data,$acl)
            $createdAcl = Get-Acl -LiteralPath $data
            if ($createdDir.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or
                $createdAcl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $admins -or
                !$createdAcl.AreAccessRulesProtected) { throw 'Unsafe service data directory' }
            New-Item -ItemType File -Path "$data\owner-$sid" | Out-Null
        }
        # sc.exe needs literal quotes in the stored ImagePath.
        $arguments = 'create SavfoxGateway binPath= "\"{0}\" --windows-service" start= auto obj= "NT SERVICE\SavfoxGateway" DisplayName= "Savfox Gateway"' -f $exe
        $created = Start-Process -FilePath "$env:SystemRoot\System32\sc.exe" -ArgumentList $arguments -WindowStyle Hidden -PassThru -Wait
        if ($created.ExitCode -ne 0) { throw "SCM registration failed ($($created.ExitCode))" }
        try {
            $serviceSid = ([Security.Principal.NTAccount]::new($account)).Translate([Security.Principal.SecurityIdentifier])
            $acl = Get-Acl $data
            $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($serviceSid,'ReadAndExecute','ContainerInherit,ObjectInherit','None','Allow'))
            Set-Acl $data $acl
            [IO.Directory]::CreateDirectory("$data\home") | Out-Null
            foreach ($file in 'home','server.log') {
                $path = Join-Path $data $file
                if (!(Test-Path $path)) { New-Item -ItemType File -Path $path | Out-Null }
                if ((Get-Item $path).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw 'Unsafe service path' }
                $acl = Get-Acl $path
                $inherit = if ($file -eq 'home') {'ContainerInherit,ObjectInherit'} else {'None'}
                $rights = if ($file -eq 'home') {'Modify'} else {'Read,Write'}
                $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($serviceSid,$rights,$inherit,'None','Allow'))
                Set-Acl $path $acl
            }
            $config = @{port=$Port;lan=[bool]$Lan;recover=[bool]$Recover} | ConvertTo-Json
            [IO.File]::WriteAllText("$data\server.json",$config)
            $bytes = New-Object byte[] 32
            [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
            [IO.File]::WriteAllText("$data\token",([BitConverter]::ToString($bytes).Replace('-','').ToLowerInvariant()))
            if ((Get-ItemProperty $key).ImagePath -ne $image) { throw 'Incorrect SCM quoting' }
            Start-GatewayService
        } catch {
            Stop-GatewayService
            Invoke-ServiceCommand delete $name
            throw
        }
    }
}
