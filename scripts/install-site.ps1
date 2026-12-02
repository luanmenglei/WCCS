#Requires -Version 7.0
#Requires -RunAsAdministrator
[CmdletBinding()]
param([switch]$PrepareImage)
$ErrorActionPreference = 'Stop'
$source = Join-Path $PSScriptRoot 'image'
. (Join-Path $source 'package/scripts/image-common.ps1')
Assert-ImageSealed $source
$incoming = Get-ImageConfiguration (Join-Path $source 'image.json')
if ($incoming.server -ne 'https://wccs-site.invalid') { throw 'site_discovery_package_required' }
$parent = [Environment]::GetFolderPath('ProgramFiles')
Assert-ClientProtected $parent
$root = Join-Path $parent 'WCCS-Image'
$lock = [IO.File]::Open(($root + '.stage.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
try {
    if (-not (Test-Path -LiteralPath $root)) {
        $staging = Join-Path $parent ('WCCS-Image-' + [guid]::NewGuid().ToString('N'))
        New-Item -ItemType Directory -Path $staging | Out-Null
        Set-ClientProtection $staging -Private
        try {
            foreach ($name in @('ca.crt','image.json','package')) {
                Copy-Item -LiteralPath (Join-Path $source $name) -Destination $staging -Recurse
            }
            Assert-ImageSealed $staging
            Move-Item -LiteralPath $staging -Destination $root
        } finally {
            if (Test-Path -LiteralPath $staging) {
                Assert-ClientTree $staging
                if ((Split-Path -Parent (Get-ClientPath $staging)) -ne $parent) { throw 'staging_path_changed' }
                Remove-Item -LiteralPath $staging -Recurse -Force
            }
        }
    }
    Assert-ClientProtected $root
    Assert-ImageSealed $root
    foreach ($name in @('image.json','package/manifest.json')) {
        if ((Get-FileHash -LiteralPath (Join-Path $root $name)).Hash -ne
            (Get-FileHash -LiteralPath (Join-Path $source $name)).Hash) { throw 'existing_site_image_differs' }
    }
    $taskName = 'WCCS-Image-Bootstrap'
    $runtime = Join-Path $root 'package/runtime/pwsh.exe'
    $script = Join-Path $root 'package/scripts/image-deployment.ps1'
    $existing = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($PrepareImage -or -not $existing) {
        & $runtime -NoProfile -NonInteractive -File $script -Action Stage -ImageDirectory $root -ExpectedMachineName ([Environment]::MachineName) -ExpectedMachineGuid (Get-ItemProperty 'HKLM:/SOFTWARE/Microsoft/Cryptography').MachineGuid
        if ($LASTEXITCODE) { throw 'site_image_stage_failed' }
    }
    if ($PrepareImage) { Write-Output '镜像已暂存，请关机捕获。克隆机下次启动会生成各自的身份。'; return }
    $task = Get-ScheduledTask -TaskName $taskName
    $arguments = '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $script + '" -Action Boot -ImageDirectory "' + $root + '"'
    if (@($task.Actions).Count -ne 1 -or $task.Actions.Execute -ne $runtime -or $task.Actions.Arguments -ne $arguments -or
        $task.Principal.UserId -notin @('SYSTEM','S-1-5-18','NT AUTHORITY\SYSTEM')) { throw 'bootstrap_task_conflict' }
    Start-ScheduledTask -TaskName $taskName
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        Start-Sleep -Milliseconds 500
        $task = Get-ScheduledTask -TaskName $taskName
    } while ($task.State -in @('Running','Queued') -and $timer.Elapsed.TotalMinutes -lt 10)
    if ($task.State -in @('Running','Queued') -or (Get-ScheduledTaskInfo -TaskName $taskName).LastTaskResult -ne 0 -or
        (Get-Service -Name $incoming.service_name).Status -ne 'Running') { throw '查看 WCCS-Image-State/status.json 核对安装结果' }
    Write-Output '客户端已运行，等待赛场发现。'
} finally { $lock.Dispose() }
