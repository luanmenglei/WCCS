#Requires -Version 7.0
param([Parameter(Mandatory)][string]$Root)
$ErrorActionPreference = 'Stop'
. (Join-Path (Split-Path -Parent $PSScriptRoot) 'client-common.ps1')

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}
function Assert-Rejected {
    param([scriptblock]$Operation)
    $rejected = $false
    try { & $Operation | Out-Null } catch { $rejected = $true }
    Assert-True $rejected 'expected_rejection'
}
function New-PackageFixture {
    param([string]$Path, [string]$Version)
    $files = @('bin/wccs-agent.exe','bin/wccs-session.exe','bin/wccs-inventory.exe','bin/wccs-login-provider.dll',
        'runtime/pwsh.exe','scripts/client-field.ps1','scripts/client-common.ps1','scripts/client-system.ps1','scripts/waiting-service.ps1','scripts/login-test.ps1')
    $records = @()
    foreach ($file in $files) {
        $destination = Join-Path $Path $file
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        [IO.File]::WriteAllText($destination, $Version + '-' + $file)
        $records += @{path=$file; size=(Get-Item -LiteralPath $destination).Length; sha256=(Get-FileHash -LiteralPath $destination).Hash.ToLowerInvariant()}
    }
    $manifest = @{schema_version=1; state_schema=1; version=$Version; target='x86_64-pc-windows-msvc'; files=$records}
    Write-ClientJson (Join-Path $Path 'manifest.json') $manifest
    return $manifest
}

$guid = '171f5b54-d837-47ee-a247-3c9da08fb632'
$boundedReceipt = Join-Path $Root 'bounded.json'
Write-ClientJson $boundedReceipt @{state='previous'}
Assert-Rejected { Write-ClientJson $boundedReceipt @{state=('测' * 3MB)} }
Assert-True ((Read-ClientJson $boundedReceipt).state -eq 'previous') 'oversize_write_replaced_receipt'
[IO.File]::WriteAllText($boundedReceipt, '{"state":"legacy"}', [Text.Encoding]::Unicode)
Assert-True ((Read-ClientJson $boundedReceipt).state -eq 'legacy') 'legacy_bom_not_read'
$key = [Security.Cryptography.ECDsa]::Create()
try {
    $request = [Security.Cryptography.X509Certificates.CertificateRequest]::new('CN=WCCS fixture', $key, 'SHA256')
    $request.CertificateExtensions.Add([Security.Cryptography.X509Certificates.X509BasicConstraintsExtension]::new($true, $false, 0, $true))
    $certificate = $request.CreateSelfSigned([DateTimeOffset]::UtcNow.AddDays(-1), [DateTimeOffset]::UtcNow.AddDays(1))
    try {
        $file = Join-Path $Root 'test-ca.crt'
        $pem = $certificate.ExportCertificatePem()
        [IO.File]::WriteAllText($file, $pem)
        $verified = Read-ClientPublicCa $file (Get-FileHash -LiteralPath $file).Hash
        try {
            [IO.File]::WriteAllText($file, $pem + [Environment]::NewLine + 'extra material')
            Assert-True ($verified.Thumbprint -eq $certificate.Thumbprint -and -not $verified.HasPrivateKey) 'ca_snapshot_changed'
            Assert-Rejected { Read-ClientPublicCa $file (Get-FileHash -LiteralPath $file).Hash }
        } finally { $verified.Dispose() }
        [IO.File]::WriteAllBytes($file, $certificate.RawData)
        Assert-Rejected { Read-ClientPublicCa $file ('0' * 64) }
        (Read-ClientPublicCa $file (Get-FileHash -LiteralPath $file).Hash).Dispose()
        [IO.File]::WriteAllBytes($file, [byte[]]($certificate.RawData + 1))
        Assert-Rejected { Read-ClientPublicCa $file (Get-FileHash -LiteralPath $file).Hash }
    } finally { $certificate.Dispose() }
} finally { $key.Dispose() }

# Run the actual mother entry point. The package's field script only reports its action;
# the test process supplies its own PowerShell runtime, synthetic machine GUID and date.
& {
    $bundle = Join-Path $Root 'offline-mother'
    $imageRoot = Join-Path $bundle 'image'
    $packageRoot = Join-Path $imageRoot 'package'
    $manifest = New-PackageFixture $packageRoot 'test-offline'
    $scripts = Split-Path -Parent $PSScriptRoot
    Copy-Item -LiteralPath (Join-Path $scripts 'image-mother.ps1') -Destination $bundle
    foreach ($name in @('client-common.ps1','image-common.ps1')) {
        Copy-Item -LiteralPath (Join-Path $scripts $name) -Destination (Join-Path $packageRoot ('scripts/' + $name))
    }
    [IO.File]::WriteAllText((Join-Path $packageRoot 'scripts/client-field.ps1'),
        'param($Action, $Target, $OutputDirectory) Write-Output ("field_action_" + $Action)')
    $manifest.files += @{path='scripts/image-common.ps1'}
    foreach ($entry in $manifest.files) {
        $file = Join-Path $packageRoot $entry.path
        $entry.sha256 = (Get-FileHash -LiteralPath $file).Hash
        $entry.size = (Get-Item -LiteralPath $file).Length
    }
    Write-ClientJson (Join-Path $packageRoot 'manifest.json') $manifest
    $caPath = Join-Path $imageRoot 'ca.crt'
    [IO.File]::WriteAllText($caPath, $pem)
    $configuration = @{schema_version=1; server='https://example.test'; ca_sha256=(Get-FileHash -LiteralPath $caPath).Hash;
        install_directory=(Join-Path $Root 'offline-install'); service_name='WCCS-Test'; image_version=$manifest.version}
    Write-ClientJson (Join-Path $imageRoot 'image.json') $configuration
    $target = $configuration.Clone()
    $target.machine_name = [Environment]::MachineName
    $target.machine_guid = $guid
    $targetPath = Join-Path $bundle 'mother-target.json'
    Write-ClientJson $targetPath $target
    $mother = Join-Path $bundle 'image-mother.ps1'
    function Get-ItemProperty { param($Path) return @{MachineGuid=$guid} }
    function Get-Date { return [DateTime]::Now.AddYears(5) }
    function Join-Path($Path, $ChildPath) {
        if ($ChildPath -eq 'package/runtime/pwsh.exe') { return (Get-Process -Id $PID).Path }
        if ($ChildPath -eq 'WCCS-Image') { return Microsoft.PowerShell.Management\Join-Path $Root 'unused-image-target' }
        Microsoft.PowerShell.Management\Join-Path $Path $ChildPath
    }
    foreach ($action in @('Diagnose','Recover')) {
        Assert-True ((& $mother -Action $action) -eq ('field_action_' + $action)) 'offline_field_action_not_reached'
    }
    foreach ($action in @('Upgrade','Start','Seal')) {
        try { & $mother -Action $action; throw 'expired_ca_accepted' }
        catch { if ($_.Exception.Message -ne 'ca_invalid_or_expired') { throw } }
    }
    $target.machine_name = 'OTHER-' + [guid]::NewGuid().ToString('N')
    Write-ClientJson $targetPath $target
    try { & $mother -Action Recover; throw 'wrong_machine_accepted' }
    catch { if ($_.Exception.Message -ne 'target_identity_mismatch') { throw } }
    [IO.File]::AppendAllText($caPath, 'changed')
    try { & $mother -Action Diagnose; throw 'changed_ca_accepted' }
    catch { if ($_.Exception.Message -ne 'ca_hash_mismatch') { throw } }
}

Assert-ClientTarget 'LAB_01' $guid 'lab_01' $guid
Assert-Rejected { Assert-ClientTarget 'LAB_02' $guid 'LAB_01' $guid }
Assert-Rejected { Assert-ClientTarget 'LAB_01' $guid 'LAB_01' ([guid]::NewGuid().ToString()) }
Assert-Rejected { Assert-ClientTarget 'LAB_01' 'malformed' 'LAB_01' $guid }
Assert-True ((Get-ClientOrigin 'https://EXAMPLE.test:443/') -eq 'https://example.test') 'origin_not_canonical'
foreach ($origin in @('http://example.test','https://user:secret@example.test','https://example.test/path','https://example.test/?token=secret','relative')) {
    Assert-Rejected { Get-ClientOrigin $origin }
}
foreach ($path in @('relative','C:','\servershare','C:safe:stream','C:ad"path')) {
    Assert-Rejected { Get-ClientPath $path }
}
foreach ($remote in @('//invalid.test/share/fixture','\/invalid.test/share/fixture','//?/UNC/invalid.test/share/fixture')) {
    & {
        function Test-Path { throw 'unexpected_filesystem_probe' }
        try { Get-ClientPath $remote; throw 'remote_path_accepted' }
        catch { if ($_.Exception.Message -ne 'absolute_local_path_required') { throw } }
    }
}
$outside = Join-Path $Root 'outside'
New-Item -ItemType Directory -Path $outside | Out-Null
$junction = Join-Path $Root 'junction'
New-Item -ItemType Junction -Path $junction -Target $outside | Out-Null
Assert-Rejected { Get-ClientPath (Join-Path $junction 'child') }
# Remove only this known test junction, without recursion or traversing its target.
Remove-Item -LiteralPath $junction

$packageA = Join-Path $Root 'package-a'
$packageB = Join-Path $Root 'package-b'
$first = New-PackageFixture $packageA 'v1'
$second = New-PackageFixture $packageB 'v2'
$null = Test-ClientPackage $packageA
[IO.File]::AppendAllText((Join-Path $packageA 'bin/wccs-agent.exe'), 'tamper')
Assert-Rejected { Test-ClientPackage $packageA }
$first = New-PackageFixture $packageA 'v1'
[IO.File]::WriteAllText((Join-Path $packageA 'extra.txt'), 'extra')
Assert-Rejected { Test-ClientPackage $packageA }
Remove-Item -LiteralPath (Join-Path $packageA 'extra.txt')
$bad = Read-ClientJson (Join-Path $packageA 'manifest.json')
$bad.files[0].path = '../outside'
Write-ClientJson (Join-Path $packageA 'manifest.json') $bad
Assert-Rejected { Test-ClientPackage $packageA }
$first = New-PackageFixture $packageA 'v1'
$installed = Join-Path $Root 'installed'
New-Item -ItemType Directory -Path (Join-Path $installed 'data') -Force | Out-Null
$requestId = [guid]::NewGuid().ToString('N')
$requestPath = Join-Path $installed 'data/system-request.json'
Write-ClientJson $requestPath @{operation=$requestId; action='Recover'}
Assert-True ((Read-ClientSystemRequest $installed $requestId 'Recover').operation -eq $requestId) 'matching_system_request_missing'
Assert-Rejected { Read-ClientSystemRequest $installed $requestId 'InitializeLogin' }
Write-ClientJson $requestPath @{operation=[guid]::NewGuid().ToString('N'); action='Recover'}
Assert-Rejected { Read-ClientSystemRequest $installed $requestId 'Recover' }
Copy-Item -LiteralPath (Join-Path $packageA 'bin') -Destination (Join-Path $installed 'bin') -Recurse
Write-ClientJson (Join-Path $installed 'installed-package.json') $first
[IO.File]::WriteAllText((Join-Path $installed 'data/device.credential'), 'SYNTHETIC_SECRET_012345')
Update-ClientBinaries $installed $packageB $second
Test-ClientBinaries (Join-Path $installed 'bin') $second
Update-ClientBinaries $installed $packageB $second
# A journal from another installed version cannot move the active or backup directories.
$manifestPath = Join-Path $installed 'installed-package.json'
$other = $second.Clone()
$other.version = 'other'
Write-ClientJson $manifestPath $other
Assert-Rejected { Restore-ClientBinaries $installed }
Test-ClientBinaries (Join-Path $installed 'bin') $second
Write-ClientJson $manifestPath $second

# Stop after the first rollback rename, then retry through the same journal.
& {
    function Move-ClientDirectory($Source, $Destination) {
        if ((Split-Path -Leaf $Source).StartsWith('backup-')) { throw 'interrupted_rollback' }
        [IO.Directory]::Move($Source, $Destination)
    }
    Assert-Rejected { Restore-ClientBinaries $installed }
}
Assert-True (-not (Test-Path -LiteralPath (Join-Path $installed 'bin'))) 'rollback_interruption_not_exercised'
Assert-True ((Read-ClientJson (Join-Path $installed 'data/update.json')).status -eq 'rolling_back') 'rollback_intent_missing'
Assert-Rejected { Assert-ClientUpdateSettled $installed }
Assert-Rejected { Update-ClientBinaries $installed $packageB $second }
Restore-ClientBinaries $installed
Restore-ClientBinaries $installed
Test-ClientBinaries (Join-Path $installed 'bin') $first
Assert-ClientUpdateSettled $installed
Assert-True ((Get-Content -LiteralPath (Join-Path $installed 'data/device.credential') -Raw) -eq 'SYNTHETIC_SECRET_012345') 'identity_changed'

# Inject the failure between the two directory renames. Use the actual production transaction.
& {
    function Move-ClientDirectory($Source, $Destination) {
        if ((Split-Path -Leaf $Source).StartsWith('staging-')) { throw 'injected_rename_failure' }
        [IO.Directory]::Move($Source, $Destination)
    }
    Assert-Rejected { Update-ClientBinaries $installed $packageB $second }
}
Test-ClientBinaries (Join-Path $installed 'bin') $first
Assert-True ((Read-ClientJson (Join-Path $installed 'data/update.json')).status -eq 'rolled_back') 'rollback_not_recorded'

# Simulate process loss after moving the old directory but before publishing the new one.
$operation = [guid]::NewGuid().ToString('N')
Write-ClientJson (Join-Path $installed 'data/update.json') @{schema_version=1; operation=$operation; status='prepared'; previous_manifest=$first; next_version='v2'}
Move-Item -LiteralPath (Join-Path $installed 'bin') -Destination (Join-Path $installed ('backup-' + $operation))
Restore-ClientBinaries $installed
Test-ClientBinaries (Join-Path $installed 'bin') $first

# A locked executable causes a real Windows rename rejection or a complete atomic update.
$handle = [IO.File]::Open((Join-Path $installed 'bin/wccs-agent.exe'), 'Open', 'Read', 'None')
try {
    try { Update-ClientBinaries $installed $packageB $second } catch { }
} finally { $handle.Dispose() }
$journal = Read-ClientJson (Join-Path $installed 'data/update.json')
if ($journal.status -ne 'committed') { Restore-ClientBinaries $installed }
$expected = if ($journal.status -eq 'committed') { $second } else { $first }
Test-ClientBinaries (Join-Path $installed 'bin') $expected
if ($journal.status -eq 'committed') { Restore-ClientBinaries $installed }
$incompatible = $second.Clone()
$incompatible.state_schema = 2
Assert-Rejected { Update-ClientBinaries $installed $packageB $incompatible }

$nestedBin = Join-Path $Root 'nested-bin'
Copy-Item -LiteralPath (Join-Path $packageA 'bin') -Destination $nestedBin -Recurse
$nestedDirectory = Join-Path $nestedBin 'helpers'
New-Item -ItemType Directory -Path $nestedDirectory | Out-Null
$nestedFile = Join-Path $nestedDirectory 'wccs-agent.exe'
Copy-Item -LiteralPath (Join-Path $nestedBin 'wccs-agent.exe') -Destination $nestedFile
$nestedManifest = $first.Clone()
$nestedManifest.files = @($first.files) + @(@{path='bin/helpers/wccs-agent.exe';
    size=(Get-Item -LiteralPath $nestedFile).Length; sha256=(Get-FileHash -LiteralPath $nestedFile).Hash})
Test-ClientBinaries $nestedBin $nestedManifest
[IO.File]::WriteAllText($nestedFile, 'changed')
Assert-Rejected { Test-ClientBinaries $nestedBin $nestedManifest }

$secret = 'SYNTHETIC_SECRET_012345'
$report = @{checks=@(@{step='server'; outcome='failed'; code='connection_unavailable'; error=$secret},
    @{step=$secret; outcome='failed'; code='file_missing'})}
$safe = @(Select-ClientChecks $report) | ConvertTo-Json -Depth 8
Assert-True (-not $safe.Contains($secret)) 'diagnostic_secret_leak'
Assert-True ($safe.Contains('connection_unavailable')) 'diagnostic_step_lost'
$tools = @{tools=@(@{tool=@{path=$secret; name=$secret}; check=@{status='unavailable'; reason='missing'; detail=$secret}})}
$safeTools = @(Select-ClientTools $tools) | ConvertTo-Json -Depth 8
Assert-True (-not $safeTools.Contains($secret)) 'tool_secret_leak'
$available = @(Select-ClientTools @{tools=@(@{check=@{status='available';value=@{file_version=@{status='unavailable';reason='missing'}}}})})
Assert-True ($available[0].status -eq 'available') 'available_tool_requires_no_reason_field'
Assert-True ($available[0].reason -eq 'not_applicable') 'available_tool_reason_invalid'

# Exercise the field workspace helper in a temporary directory. ACL writes are
# captured in memory so the development machine needs no elevated permissions.
$launcher = Join-Path (Split-Path -Parent $PSScriptRoot) 'field-test.ps1'
$ast = [Management.Automation.Language.Parser]::ParseFile($launcher, [ref]$null, [ref]$null)
$definition = $ast.Find({ param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Initialize-FieldWorkspace'
}, $true)
. ([scriptblock]::Create($definition.Extent.Text))
$script:workspaceAcl = [Security.AccessControl.DirectorySecurity]::new()
$script:workspaceAcl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
$script:workspaceAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
    [Security.Principal.SecurityIdentifier]::new('S-1-5-18'), 'FullControl',
    'ContainerInherit,ObjectInherit', 'None', 'Allow'))
$script:workspaceAclWrites = 0
function Get-Acl { param([string]$LiteralPath) return $script:workspaceAcl }
function Set-Acl {
    param([string]$LiteralPath, $AclObject)
    $script:workspaceAcl = $AclObject
    $script:workspaceAclWrites += 1
}
$workspace = Join-Path $Root 'contest-work'
Initialize-FieldWorkspace $workspace
$savedFile = Join-Path $workspace 'saved.cpp'
[IO.File]::WriteAllText($savedFile, 'int main() {}')
Initialize-FieldWorkspace $workspace
Assert-True ((Get-Content -LiteralPath $savedFile -Raw) -eq 'int main() {}') 'workspace_files_changed'
$rules = @($script:workspaceAcl.GetAccessRules($true, $false, [Security.Principal.SecurityIdentifier]))
$users = @($rules | Where-Object { $_.IdentityReference.Value -eq 'S-1-5-32-545' })
Assert-True ($users.Count -eq 1 -and ($users[0].FileSystemRights -band [Security.AccessControl.FileSystemRights]::Modify)) 'workspace_modify_missing_or_duplicated'
Assert-True (@($rules | Where-Object { $_.IdentityReference.Value -eq 'S-1-5-18' }).Count -eq 1) 'workspace_system_acl_lost'
Assert-Rejected { Initialize-FieldWorkspace $savedFile }
$workspaceLink = Join-Path $Root 'workspace-link'
New-Item -ItemType Junction -Path $workspaceLink -Target $outside | Out-Null
Assert-Rejected { Initialize-FieldWorkspace $workspaceLink }
Remove-Item -LiteralPath $workspaceLink
Assert-True ($script:workspaceAclWrites -eq 2) 'workspace_rejection_changed_acl'
. (Join-Path (Split-Path -Parent $PSScriptRoot) 'image-common.ps1')
$supportSource = Join-Path $Root 'support-source'
$null = New-PackageFixture (Join-Path $supportSource 'old-runtime') 'old-runtime'
$supportDestination = Join-Path $Root 'support-destination'
$supportStaging = Join-Path $Root 'support-staging'
# A self-consistent copy from a different package must not be published.
& {
    function Copy-Item($LiteralPath, $Destination, [switch]$Recurse) {
        Microsoft.PowerShell.Management\Copy-Item -LiteralPath $LiteralPath -Destination $Destination -Recurse:$Recurse
        $changed = Read-ClientJson (Join-Path $Destination 'manifest.json')
        $changed.version = 'another-version'
        Write-ClientJson (Join-Path $Destination 'manifest.json') $changed
    }
    Assert-Rejected { Copy-ImageSupportPackages $supportSource $supportDestination $supportStaging }
}
Assert-True (-not (Test-Path -LiteralPath (Join-Path $supportDestination 'old-runtime'))) 'different_support_package_published'
New-Item -ItemType Directory -Path (Join-Path $supportStaging 'old-runtime') -Force | Out-Null
[IO.File]::WriteAllText((Join-Path $supportStaging 'old-runtime/partial'), 'interrupted copy')
Copy-ImageSupportPackages $supportSource $supportDestination $supportStaging
Copy-ImageSupportPackages $supportSource $supportDestination $supportStaging
$null = Test-ClientPackage (Join-Path $supportDestination 'old-runtime')
[IO.File]::WriteAllText((Join-Path $supportDestination 'old-runtime/runtime/pwsh.exe'), 'external change')
Assert-Rejected { Copy-ImageSupportPackages $supportSource $supportDestination $supportStaging }
Write-Output 'client_common_checks_passed'

# Package/receipt selection uses synthetic files under the caller's temporary root.
function Assert-ClientProtected { param([string]$Path) }
$bootImage = Join-Path $Root 'boot-image'
$baseline = New-PackageFixture $bootImage 'baseline'
$bootRoot = Join-Path $Root 'boot-install'
$bootIdentity = @{device_id='image-synthetic'}
$bootConfiguration = @{service_name='WCCS-Test'; server='https://example.test'}
$plan = Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration
Assert-True ($plan.action -eq 'Install') 'fresh_image_did_not_install'
New-Item -ItemType Directory -Path (Join-Path $bootRoot 'data') -Force | Out-Null
Assert-Rejected { Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration }
$bootReceipt = @{machine_name='503-41'; machine_guid=$guid; device_id='image-synthetic'; service_name='WCCS-Test'; server='https://example.test'; complete=$false}
Write-ClientJson (Join-Path $bootRoot 'field-installation.json') $bootReceipt
Assert-True ((Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration).action -eq 'Install') 'partial_install_did_not_retry'
$newPackage = Join-Path $bootRoot 'packages/new-version'
$newManifest = New-PackageFixture $newPackage 'new-version'
Copy-Item -LiteralPath (Join-Path $newPackage 'bin') -Destination (Join-Path $bootRoot 'bin') -Recurse
Write-ClientJson (Join-Path $bootRoot 'installed-package.json') $newManifest
$bootReceipt.complete = $true
Write-ClientJson (Join-Path $bootRoot 'field-installation.json') $bootReceipt
$plan = Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration
Assert-True ($plan.action -eq 'Start' -and $plan.package -eq $newPackage) 'boot_reverted_upgraded_package'
Assert-Rejected { Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-42' $guid $bootConfiguration }
Assert-Rejected { Get-ImageBootPlan $bootRoot $bootImage @{device_id='other'} '503-41' $guid $bootConfiguration }
Write-ClientJson (Join-Path $bootRoot 'data/update.json') @{schema_version=1;status='prepared'}
Assert-True ((Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration).action -eq 'Rollback') 'partial_upgrade_did_not_recover'
Write-ClientJson (Join-Path $bootRoot 'data/update.json') @{schema_version=1;status='rolling_back'}
Assert-True ((Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration).action -eq 'Rollback') 'partial_rollback_did_not_resume'
Write-ClientJson (Join-Path $bootRoot 'data/update.json') @{schema_version=1;status='rolled_back'}
Assert-True ((Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration).action -eq 'Start') 'rollback_did_not_start'
$newManifest.state_schema = 2
Write-ClientJson (Join-Path $bootRoot 'installed-package.json') $newManifest
Assert-Rejected { Get-ImageBootPlan $bootRoot $bootImage $bootIdentity '503-41' $guid $bootConfiguration }
Write-Output 'image_boot_version_checks_passed'
