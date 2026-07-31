#Requires -Version 7.2

<#
.SYNOPSIS
    Computes the reproducible treepp release build-input digest.

.DESCRIPTION
    Hashes the HEAD Git blobs for tracked Cargo/build inputs using the 1.0.0
    release manifest algorithm. Reading blobs instead of checkout bytes makes
    the digest independent of core.autocrlf and other worktree conversions.
    Paths are strict UTF-8, normalized to '/', rejected if they contain a
    newline, and sorted by the ordinal order of their UTF-8 bytes.

.PARAMETER RepositoryRoot
    The treepp Git worktree whose tracked build inputs are hashed.

.PARAMETER ManifestPath
    Optional path that receives the exact UTF-8-without-BOM manifest bytes.

.EXAMPLE
    ./scripts/Get-TreeppBuildInputDigest.ps1 -RepositoryRoot .
#>

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string] $RepositoryRoot,

    [Parameter()]
    [ValidateNotNullOrEmpty()]
    [string] $ManifestPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Compare-TreeppByteArray {
    param(
        [Parameter(Mandatory = $true)]
        [byte[]] $Left,

        [Parameter(Mandatory = $true)]
        [byte[]] $Right
    )

    $sharedLength = [Math]::Min($Left.Length, $Right.Length)
    for ($index = 0; $index -lt $sharedLength; $index++) {
        if ($Left[$index] -lt $Right[$index]) {
            return -1
        }
        if ($Left[$index] -gt $Right[$index]) {
            return 1
        }
    }
    return $Left.Length.CompareTo($Right.Length)
}

function Invoke-TreeppGitLsTree {
    param(
        [Parameter(Mandatory = $true)]
        [string] $Root
    )

    $strictUtf8 = [System.Text.UTF8Encoding]::new($false, $true)
    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = 'git'
    $startInfo.WorkingDirectory = $Root
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardOutputEncoding = $strictUtf8
    $startInfo.StandardErrorEncoding = $strictUtf8
    foreach ($argument in @(
            'ls-tree',
            '-r',
            '-z',
            '--full-tree',
            'HEAD',
            '--',
            'Cargo.toml',
            'Cargo.lock',
            'src',
            '.cargo',
            'build.rs',
            'rust-toolchain*'
        )) {
        [void] $startInfo.ArgumentList.Add($argument)
    }

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    try {
        if (-not $process.Start()) {
            throw 'Failed to start git ls-tree.'
        }
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        if ($process.ExitCode -ne 0) {
            throw "git ls-tree failed with exit code $($process.ExitCode): $stderr"
        }
        return $stdout
    }
    finally {
        $process.Dispose()
    }
}

function Get-TreeppGitBlob {
    param(
        [Parameter(Mandatory = $true)]
        [string] $Root,

        [Parameter(Mandatory = $true)]
        [ValidatePattern('^[0-9a-f]+$')]
        [string] $ObjectId
    )

    $strictUtf8 = [System.Text.UTF8Encoding]::new($false, $true)
    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = 'git'
    $startInfo.WorkingDirectory = $Root
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardErrorEncoding = $strictUtf8
    foreach ($argument in @('cat-file', 'blob', $ObjectId)) {
        [void] $startInfo.ArgumentList.Add($argument)
    }

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stdout = [System.IO.MemoryStream]::new()
    try {
        if (-not $process.Start()) {
            throw "Failed to read Git blob '$ObjectId'."
        }
        $stdoutTask = $process.StandardOutput.BaseStream.CopyToAsync($stdout)
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        [void] $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        if ($process.ExitCode -ne 0) {
            throw "git cat-file failed for '$ObjectId' with exit code $($process.ExitCode): $stderr"
        }
        return ,$stdout.ToArray()
    }
    finally {
        $stdout.Dispose()
        $process.Dispose()
    }
}

$resolvedRoot = [System.IO.Path]::GetFullPath($RepositoryRoot)
if (-not [System.IO.Directory]::Exists($resolvedRoot)) {
    throw "Repository root does not exist: '$resolvedRoot'."
}

$tracked = Invoke-TreeppGitLsTree -Root $resolvedRoot
$treeEntries = @($tracked.Split([char] 0, [System.StringSplitOptions]::RemoveEmptyEntries))
if ($treeEntries.Count -eq 0) {
    throw "No tracked treepp build inputs were found under '$resolvedRoot'."
}

$strictUtf8 = [System.Text.UTF8Encoding]::new($false, $true)
$entries = [System.Collections.Generic.List[object]]::new()
foreach ($treeEntry in $treeEntries) {
    $separator = $treeEntry.IndexOf("`t", [System.StringComparison]::Ordinal)
    if ($separator -le 0 -or $separator -eq $treeEntry.Length - 1) {
        throw "Malformed git ls-tree entry: '$treeEntry'."
    }
    $metadata = $treeEntry.Substring(0, $separator).Split(
        ' ',
        [System.StringSplitOptions]::RemoveEmptyEntries
    )
    if ($metadata.Count -ne 3 -or $metadata[1] -ne 'blob') {
        throw "Build input is not a Git blob: '$treeEntry'."
    }
    $objectId = $metadata[2]
    if ($objectId -notmatch '^[0-9a-f]+$') {
        throw "Build input has an invalid Git object ID: '$treeEntry'."
    }
    $pathString = $treeEntry.Substring($separator + 1)
    $normalizedPath = $pathString.Replace('\', '/')
    if ($normalizedPath.Contains("`n") -or $normalizedPath.Contains("`r")) {
        throw "Tracked build-input path contains a newline: '$normalizedPath'."
    }
    $pathBytes = $strictUtf8.GetBytes($normalizedPath)
    $entries.Add([PSCustomObject]@{
            Path     = $normalizedPath
            PathBytes = $pathBytes
            ObjectId = $objectId
        })
}

$comparison = [System.Comparison[object]] {
    param($left, $right)
    Compare-TreeppByteArray -Left $left.PathBytes -Right $right.PathBytes
}
$entries.Sort($comparison)

$manifestStream = [System.IO.MemoryStream]::new()
try {
    foreach ($entry in $entries) {
        [byte[]] $blobBytes = Get-TreeppGitBlob `
            -Root $resolvedRoot `
            -ObjectId $entry.ObjectId
        $fileHash = [System.Convert]::ToHexString(
            [System.Security.Cryptography.SHA256]::HashData($blobBytes)
        ).ToLowerInvariant()
        $lineBytes = $strictUtf8.GetBytes("$fileHash  $($entry.Path)`n")
        $manifestStream.Write($lineBytes, 0, $lineBytes.Length)
    }

    $manifestBytes = $manifestStream.ToArray()
}
finally {
    $manifestStream.Dispose()
}

if ($PSBoundParameters.ContainsKey('ManifestPath')) {
    $resolvedManifest = [System.IO.Path]::GetFullPath($ManifestPath)
    $manifestParent = [System.IO.Path]::GetDirectoryName($resolvedManifest)
    if ([string]::IsNullOrEmpty($manifestParent)) {
        throw "Manifest path has no parent directory: '$resolvedManifest'."
    }
    [System.IO.Directory]::CreateDirectory($manifestParent) | Out-Null
    [System.IO.File]::WriteAllBytes($resolvedManifest, $manifestBytes)
}

$digest = [System.Convert]::ToHexString(
    [System.Security.Cryptography.SHA256]::HashData($manifestBytes)
).ToLowerInvariant()
Write-Output $digest
