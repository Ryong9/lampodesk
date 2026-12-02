param([Parameter(Mandatory)] [string] $Relay)
$ErrorActionPreference = 'Stop'

function Invoke-Init([string] $Path) {
    # init prints the connection code on success. Keep both native streams out of test output.
    $ErrorActionPreference = 'Continue'
    & $Relay --config $Path init --public-ip 127.0.0.1 2>$null | Out-Null
    return $LASTEXITCODE
}

$dir = Join-Path ([IO.Path]::GetTempPath()) ('lampodesk-relay-' + [guid]::NewGuid())
$null = [IO.Directory]::CreateDirectory($dir)
try {
    $sid = [Security.Principal.SecurityIdentifier]
    $owner = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $users = $sid::new([Security.Principal.WellKnownSidType]::BuiltinUsersSid, $null)
    $rule = [Security.AccessControl.FileSystemAccessRule]::new(
        $users, 'ReadAndExecute', 'ContainerInherit, ObjectInherit', 'None', 'Allow')
    $parentAcl = [IO.Directory]::GetAccessControl($dir)
    $parentAcl.AddAccessRule($rule)
    [IO.Directory]::SetAccessControl($dir, $parentAcl)

    $existing = Join-Path $dir 'existing.toml'
    [IO.File]::WriteAllText($existing, 'keep this file')
    $original = [IO.File]::GetAccessControl($existing)
    $inherited = $original.GetAccessRules($false, $true, $sid) | Where-Object {
        $_.IdentityReference -eq $users -and ($_.FileSystemRights -band [Security.AccessControl.FileSystemRights]::ReadData)
    }
    if (!$inherited) { throw 'Test setup did not inherit the Users read grant' }
    if ((Invoke-Init $existing) -eq 0 -or [IO.File]::ReadAllText($existing) -ne 'keep this file' -or
        [IO.File]::GetAccessControl($existing).GetSecurityDescriptorSddlForm('Access, Owner, Group') -ne
        $original.GetSecurityDescriptorSddlForm('Access, Owner, Group')) { throw 'Existing file was not preserved' }
    if ((Invoke-Init ("${existing}:alternate")) -eq 0) { throw 'Created a stream on an existing file' }

    $file = Join-Path $dir 'relay.toml'
    if ((Invoke-Init $file) -ne 0) { throw 'Initial creation failed' }
    $acl = [IO.File]::GetAccessControl($file)
    if ($acl.GetOwner($sid) -ne $owner -or !$acl.AreAccessRulesProtected) { throw 'Wrong owner or unprotected DACL' }
    $rules = @($acl.GetAccessRules($true, $true, $sid))
    $readWrite = [Security.AccessControl.FileSystemRights]'Read, Write'
    if ($rules.Count -ne 1 -or $rules[0].IsInherited -or $rules[0].IdentityReference -ne $owner -or
        $rules[0].AccessControlType -ne 'Allow' -or ($rules[0].FileSystemRights -band $readWrite) -ne $readWrite) {
        throw 'Expected a single explicit read/write allow entry for the process user'
    }
    $handle = [IO.File]::Open($file, 'Open', 'ReadWrite', 'None')
    $handle.Dispose()
} finally {
    [IO.Directory]::Delete($dir, $true)
}
