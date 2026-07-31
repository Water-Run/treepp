#Requires -Version 7.2

<#
.SYNOPSIS
    Collects reproducible treepp 1.0.0 release performance evidence.

.DESCRIPTION
    Builds the pinned 0.5.0 baseline and an exact candidate checkpoint in
    isolated Git worktrees and target directories. It validates equal work,
    runs two warmups and twenty ABBA samples per side, records elapsed time and
    PeakWorkingSet64, writes the four raw evidence artifacts, and invokes the
    ignored Rust validator. PowerShell is the sole owner of timed processes.

.PARAMETER RepositoryRoot
    A treepp worktree belonging to the repository under test.

.PARAMETER CandidateCheckpoint
    Exact 40-character commit used to build the candidate binary.

.PARAMETER BuildInputDigest
    Exact digest from Get-TreeppBuildInputDigest.ps1 for the candidate.

.PARAMETER EvidenceRoot
    Requested evidence directory. Artifacts are written only below its raw/
    child directory.

.PARAMETER BaselineCommit
    Baseline commit. The only accepted value is the pinned 0.5.0 commit.

.PARAMETER WhatIf
    Validates provenance and prints the complete plan without creating
    worktrees, fixtures, builds, samples, or artifacts.
#>

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string] $RepositoryRoot,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9a-f]{40}$')]
    [string] $CandidateCheckpoint,

    [Parameter(Mandatory = $true)]
    [ValidatePattern('^[0-9a-f]{64}$')]
    [string] $BuildInputDigest,

    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string] $EvidenceRoot,

    [Parameter()]
    [ValidatePattern('^[0-9a-f]{40}$')]
    [string] $BaselineCommit = '47f19fa110f6ba1d9671048a72d41fd281720e03',

    [Parameter()]
    [switch] $WhatIf
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$PinnedBaseline = '47f19fa110f6ba1d9671048a72d41fd281720e03'
$WarmupCount = 2
$SampleCountPerSide = 20
$ConPtyRepetitions = 5
$TargetTriple = 'x86_64-pc-windows-msvc'
$ExpectedBaselineVersion = @'
tree++ version 0.5.0

A much better Windows tree command.

author: WaterRun
link: https://github.com/Water-Run/treepp
'@ -replace "`r`n", "`n"
$RequiredCases = @(
    'streaming_core',
    'batch_t1',
    'batch_t2',
    'batch_t4',
    'batch_t8',
    'batch_t16',
    'batch_t32',
    'disk_usage',
    'deep_disk_usage_level',
    'gitignore_dense',
    'wide',
    'deep',
    'many_small_files'
)
$InvariantTests = @(
    'scan::batch::tests::disk_usage_depth_boundary_uses_no_hidden_nodes',
    'scan::reader::tests::directory_reader_reads_once_and_statuses_each_retained_entry_once',
    'scan::reader::tests::directory_reader_uses_only_exact_gitignore_name_independent_of_raw_order',
    'scan::batch::tests::batch_counts_visible_nodes_during_ordered_construction'
)
$Utf8NoBom = [System.Text.UTF8Encoding]::new($false, $true)

function Invoke-TreeppTool {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)]
        [string] $FileName,

        [Parameter()]
        [string[]] $ArgumentList = @(),

        [Parameter(Mandatory = $true)]
        [string] $WorkingDirectory,

        [Parameter()]
        [switch] $Echo
    )

    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FileName
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.StandardOutputEncoding = $Utf8NoBom
    $startInfo.StandardErrorEncoding = $Utf8NoBom
    foreach ($argument in $ArgumentList) {
        [void] $startInfo.ArgumentList.Add($argument)
    }

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    try {
        if (-not $process.Start()) {
            throw "Failed to start '$FileName'."
        }
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        if ($Echo) {
            if (-not [string]::IsNullOrEmpty($stdout)) {
                Write-Host $stdout.TrimEnd()
            }
            if (-not [string]::IsNullOrEmpty($stderr)) {
                Write-Host $stderr.TrimEnd()
            }
        }
        if ($process.ExitCode -ne 0) {
            $displayArguments = $ArgumentList -join ' '
            throw "'$FileName $displayArguments' failed with exit code $($process.ExitCode).`n$stderr"
        }
        return [PSCustomObject]@{
            ExitCode = $process.ExitCode
            Stdout   = $stdout
            Stderr   = $stderr
        }
    }
    finally {
        $process.Dispose()
    }
}

function Get-TreeppSha256 {
    param(
        [Parameter(Mandatory = $true)]
        [string] $LiteralPath
    )

    if (-not [System.IO.File]::Exists($LiteralPath)) {
        throw "Cannot hash missing file '$LiteralPath'."
    }
    return [System.Convert]::ToHexString(
        [System.Security.Cryptography.SHA256]::HashData(
            [System.IO.File]::ReadAllBytes($LiteralPath)
        )
    ).ToLowerInvariant()
}

function Get-TreeppBytesSha256 {
    param(
        [Parameter(Mandatory = $true)]
        [byte[]] $Bytes
    )

    return [System.Convert]::ToHexString(
        [System.Security.Cryptography.SHA256]::HashData($Bytes)
    ).ToLowerInvariant()
}

function Write-TreeppUtf8 {
    param(
        [Parameter(Mandatory = $true)]
        [string] $LiteralPath,

        [Parameter(Mandatory = $true)]
        [string] $Content
    )

    $normalized = $Content.Replace("`r`n", "`n").Replace("`r", "`n")
    [System.IO.File]::WriteAllText($LiteralPath, $normalized, $Utf8NoBom)
}

function Write-TreeppJson {
    param(
        [Parameter(Mandatory = $true)]
        [string] $LiteralPath,

        [Parameter(Mandatory = $true)]
        [object] $InputObject
    )

    $json = $InputObject | ConvertTo-Json -Depth 20
    Write-TreeppUtf8 -LiteralPath $LiteralPath -Content "$json`n"
}

function Get-TreeppFixtureDigest {
    param(
        [Parameter(Mandatory = $true)]
        [string] $Root
    )

    $paths = [System.IO.Directory]::EnumerateFileSystemEntries(
        $Root,
        '*',
        [System.IO.SearchOption]::AllDirectories
    ) | ForEach-Object {
        [System.IO.Path]::GetRelativePath($Root, $_).Replace('\', '/')
    }
    $paths = @($paths)
    [System.Array]::Sort($paths, [System.StringComparer]::Ordinal)
    $builder = [System.Text.StringBuilder]::new()
    [void] $builder.Append("R`n")
    foreach ($relativePath in $paths) {
        $nativePath = $relativePath.Replace(
            '/',
            [System.IO.Path]::DirectorySeparatorChar
        )
        $absolutePath = [System.IO.Path]::Combine($Root, $nativePath)
        if ([System.IO.Directory]::Exists($absolutePath)) {
            [void] $builder.Append("D  $relativePath`n")
        }
        else {
            $length = [System.IO.FileInfo]::new($absolutePath).Length
            $hash = Get-TreeppSha256 -LiteralPath $absolutePath
            [void] $builder.Append("F  $length  $hash  $relativePath`n")
        }
    }
    return Get-TreeppBytesSha256 -Bytes (
        $Utf8NoBom.GetBytes($builder.ToString())
    )
}

function Get-TreeppWorkloadDigest {
    param(
        [Parameter(Mandatory = $true)]
        [string] $FixtureDigest,

        [Parameter(Mandatory = $true)]
        [string[]] $Arguments
    )

    $manifest = "$FixtureDigest`n$($Arguments -join "`n")`n"
    return Get-TreeppBytesSha256 -Bytes ($Utf8NoBom.GetBytes($manifest))
}

function New-TreeppCoreFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    for ($moduleIndex = 0; $moduleIndex -lt 64; $moduleIndex++) {
        $module = [System.IO.Path]::Combine($Root, "module-$($moduleIndex.ToString('D3'))")
        $source = [System.IO.Path]::Combine($module, 'src')
        $tests = [System.IO.Path]::Combine($module, 'tests')
        [System.IO.Directory]::CreateDirectory($source) | Out-Null
        [System.IO.Directory]::CreateDirectory($tests) | Out-Null
        for ($fileIndex = 0; $fileIndex -lt 32; $fileIndex++) {
            [System.IO.File]::WriteAllBytes(
                [System.IO.Path]::Combine($source, "source-$($fileIndex.ToString('D3')).rs"),
                [byte[]]::new(0)
            )
            [System.IO.File]::WriteAllBytes(
                [System.IO.Path]::Combine($tests, "test-$($fileIndex.ToString('D3')).rs"),
                [byte[]]::new(0)
            )
        }
    }
    return [PSCustomObject]@{ Root = $Root; VisibleWithFiles = 4288 }
}

function New-TreeppDeepDiskUsageFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    $parents = @($Root)
    for ($depth = 0; $depth -lt 6; $depth++) {
        $next = [System.Collections.Generic.List[string]]::new()
        foreach ($parent in $parents) {
            for ($branch = 0; $branch -lt 4; $branch++) {
                $child = [System.IO.Path]::Combine(
                    $parent,
                    "d$($depth.ToString('D1'))$($branch.ToString('D1'))"
                )
                [System.IO.Directory]::CreateDirectory($child) | Out-Null
                for ($fileIndex = 0; $fileIndex -lt 4; $fileIndex++) {
                    [System.IO.File]::WriteAllBytes(
                        [System.IO.Path]::Combine($child, "f$fileIndex.bin"),
                        [byte[]]::new(0)
                    )
                }
                $next.Add($child)
            }
        }
        $parents = $next.ToArray()
    }
    return [PSCustomObject]@{ Root = $Root; VisibleAtLevelOne = 4 }
}

function New-TreeppGitignoreFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    Write-TreeppUtf8 -LiteralPath ([System.IO.Path]::Combine($Root, '.gitignore')) -Content "cache/`n"
    for ($packageIndex = 0; $packageIndex -lt 128; $packageIndex++) {
        $package = [System.IO.Path]::Combine(
            $Root,
            "package-$($packageIndex.ToString('D3'))"
        )
        $source = [System.IO.Path]::Combine($package, 'src')
        $cache = [System.IO.Path]::Combine($package, 'cache')
        [System.IO.Directory]::CreateDirectory($source) | Out-Null
        [System.IO.Directory]::CreateDirectory($cache) | Out-Null
        Write-TreeppUtf8 -LiteralPath ([System.IO.Path]::Combine($package, '.gitignore')) -Content "*.tmp`n"
        for ($fileIndex = 0; $fileIndex -lt 24; $fileIndex++) {
            [System.IO.File]::WriteAllBytes(
                [System.IO.Path]::Combine($source, "source-$($fileIndex.ToString('D3')).rs"),
                [byte[]]::new(0)
            )
        }
        for ($fileIndex = 0; $fileIndex -lt 12; $fileIndex++) {
            [System.IO.File]::WriteAllBytes(
                [System.IO.Path]::Combine($cache, "ignored-$($fileIndex.ToString('D3')).tmp"),
                [byte[]]::new(0)
            )
        }
    }
    return [PSCustomObject]@{ Root = $Root; VisibleWithFiles = 3457 }
}

function New-TreeppWideFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    for ($index = 0; $index -lt 2500; $index++) {
        [System.IO.Directory]::CreateDirectory(
            [System.IO.Path]::Combine($Root, "directory-$($index.ToString('D4'))")
        ) | Out-Null
    }
    return [PSCustomObject]@{ Root = $Root; VisibleDirectories = 2500 }
}

function New-TreeppDeepFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    $current = $Root
    for ($index = 0; $index -lt 40; $index++) {
        $current = [System.IO.Path]::Combine($current, "d$($index.ToString('D2'))")
        [System.IO.Directory]::CreateDirectory($current) | Out-Null
    }
    return [PSCustomObject]@{ Root = $Root; VisibleDirectories = 40 }
}

function New-TreeppManyFilesFixture {
    param([Parameter(Mandatory = $true)][string] $Root)

    [System.IO.Directory]::CreateDirectory($Root) | Out-Null
    # Keep one directory so both releases take the same native-compatible
    # document-ending path; the workload is still dominated by the 10,000
    # small files it is intended to measure.
    [System.IO.Directory]::CreateDirectory(
        [System.IO.Path]::Combine($Root, 'directory')
    ) | Out-Null
    for ($index = 0; $index -lt 10000; $index++) {
        [System.IO.File]::WriteAllBytes(
            [System.IO.Path]::Combine($Root, "file-$($index.ToString('D5')).txt"),
            [byte[]]::new(0)
        )
    }
    return [PSCustomObject]@{ Root = $Root; VisibleNodes = 10001 }
}

function Invoke-TreeppCaptured {
    param(
        [Parameter(Mandatory = $true)][string] $Binary,
        [Parameter(Mandatory = $true)][string[]] $Arguments,
        [Parameter(Mandatory = $true)][string] $WorkingDirectory,
        [Parameter(Mandatory = $true)][string] $StdoutPath,
        [Parameter(Mandatory = $true)][string] $StderrPath
    )

    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $Binary
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    foreach ($argument in $Arguments) {
        [void] $startInfo.ArgumentList.Add($argument)
    }
    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stdoutFile = [System.IO.File]::Create($StdoutPath)
    $stderrFile = [System.IO.File]::Create($StderrPath)
    try {
        if (-not $process.Start()) {
            throw "Failed to start '$Binary'."
        }
        $stdoutTask = $process.StandardOutput.BaseStream.CopyToAsync($stdoutFile)
        $stderrTask = $process.StandardError.BaseStream.CopyToAsync($stderrFile)
        $process.WaitForExit()
        [void] $stdoutTask.GetAwaiter().GetResult()
        [void] $stderrTask.GetAwaiter().GetResult()
        $stdoutFile.Flush()
        $stderrFile.Flush()
        return $process.ExitCode
    }
    finally {
        $stdoutFile.Dispose()
        $stderrFile.Dispose()
        $process.Dispose()
    }
}

function Get-TreeppVisibleNodeCount {
    param([Parameter(Mandatory = $true)][string] $OutputPath)

    $text = [System.IO.File]::ReadAllText($OutputPath, $Utf8NoBom)
    $nonEmptyLines = @(
        $text.Replace("`r`n", "`n").Replace("`r", "`n").Split("`n") |
            Where-Object { $_.Length -gt 0 }
    )
    if ($nonEmptyLines.Count -lt 1) {
        throw "Preflight output '$OutputPath' has no root line."
    }
    return [uint64] ($nonEmptyLines.Count - 1)
}

function Invoke-TreeppTimed {
    param(
        [Parameter(Mandatory = $true)][string] $Binary,
        [Parameter(Mandatory = $true)][string[]] $Arguments,
        [Parameter(Mandatory = $true)][string] $WorkingDirectory
    )

    $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $Binary
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    foreach ($argument in $Arguments) {
        [void] $startInfo.ArgumentList.Add($argument)
    }

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stopwatch = [System.Diagnostics.Stopwatch]::new()
    $peak = [uint64] 0
    try {
        $stopwatch.Start()
        if (-not $process.Start()) {
            throw "Failed to start timed binary '$Binary'."
        }
        $stdoutTask = $process.StandardOutput.BaseStream.CopyToAsync(
            [System.IO.Stream]::Null
        )
        $stderrTask = $process.StandardError.BaseStream.CopyToAsync(
            [System.IO.Stream]::Null
        )
        do {
            try {
                $process.Refresh()
                $peak = [Math]::Max($peak, [uint64] $process.PeakWorkingSet64)
            }
            catch {
                # The exact process may exit between refresh and sampling.
            }
            $exited = $process.WaitForExit(1)
        } while (-not $exited)
        $stopwatch.Stop()
        try {
            $process.Refresh()
            $peak = [Math]::Max($peak, [uint64] $process.PeakWorkingSet64)
        }
        catch {
            # A final sample is best effort; the loop already observed the process.
        }
        [void] $stdoutTask.GetAwaiter().GetResult()
        [void] $stderrTask.GetAwaiter().GetResult()
        $elapsedNanoseconds = [uint64] [Math]::Max(
            1,
            [Math]::Round(
                [decimal] $stopwatch.ElapsedTicks * 1000000000 /
                    [System.Diagnostics.Stopwatch]::Frequency
            )
        )
        return [PSCustomObject]@{
            ExitCode                  = $process.ExitCode
            ElapsedNanoseconds        = $elapsedNanoseconds
            PeakWorkingSetBytes       = $peak
        }
    }
    finally {
        $stopwatch.Stop()
        $process.Dispose()
    }
}

function New-TreeppAbbaSchedule {
    $schedule = [System.Collections.Generic.List[string]]::new()
    for ($round = 0; $round -lt ($SampleCountPerSide / 2); $round++) {
        if ($round % 2 -eq 0) {
            $schedule.AddRange([string[]] @('baseline', 'candidate', 'candidate', 'baseline'))
        }
        else {
            $schedule.AddRange([string[]] @('candidate', 'baseline', 'baseline', 'candidate'))
        }
    }
    return $schedule.ToArray()
}

function Get-TreeppMedian {
    param([Parameter(Mandatory = $true)][uint64[]] $Values)

    if ($Values.Count -eq 0) {
        throw 'Median requires at least one value.'
    }
    [System.Array]::Sort($Values)
    $middle = [int] ($Values.Count / 2)
    if ($Values.Count % 2 -eq 0) {
        return [uint64] (
            [uint64] ($Values[$middle - 1] / 2) +
            [uint64] ($Values[$middle] / 2) +
            [uint64] (($Values[$middle - 1] % 2 + $Values[$middle] % 2) / 2)
        )
    }
    return [uint64] $Values[$middle]
}

function Get-TreeppP95 {
    param([Parameter(Mandatory = $true)][uint64[]] $Values)

    if ($Values.Count -eq 0) {
        throw 'P95 requires at least one value.'
    }
    [System.Array]::Sort($Values)
    $rank = [int] [Math]::Ceiling(0.95 * $Values.Count)
    return [uint64] $Values[$rank - 1]
}

function Test-TreeppRatio {
    param(
        [Parameter(Mandatory = $true)][uint64] $Candidate,
        [Parameter(Mandatory = $true)][uint64] $Baseline,
        [Parameter(Mandatory = $true)][uint64] $AllowedNumerator,
        [Parameter(Mandatory = $true)][uint64] $AllowedDenominator
    )

    return (
        [decimal] $Candidate * $AllowedDenominator -le
        [decimal] $Baseline * $AllowedNumerator
    )
}

function Get-TreeppGateReport {
    param(
        [Parameter(Mandatory = $true)][object[]] $Samples,
        [Parameter(Mandatory = $true)][uint64] $HiddenNodeConstructions
    )

    $caseReports = [System.Collections.Generic.List[object]]::new()
    foreach ($caseName in $RequiredCases) {
        $baseline = @(
            $Samples |
                Where-Object {
                    $_.case -eq $caseName -and $_.implementation -eq 'baseline'
                }
        )
        $candidate = @(
            $Samples |
                Where-Object {
                    $_.case -eq $caseName -and $_.implementation -eq 'candidate'
                }
        )
        $baselineMedian = Get-TreeppMedian -Values @(
            $baseline | ForEach-Object { [uint64] $_.elapsed_ns }
        )
        $candidateMedian = Get-TreeppMedian -Values @(
            $candidate | ForEach-Object { [uint64] $_.elapsed_ns }
        )
        $baselinePeak = Get-TreeppP95 -Values @(
            $baseline | ForEach-Object { [uint64] $_.peak_working_set_bytes }
        )
        $candidatePeak = Get-TreeppP95 -Values @(
            $candidate | ForEach-Object { [uint64] $_.peak_working_set_bytes }
        )

        if ($caseName -eq 'streaming_core' -or $caseName.StartsWith('batch_t')) {
            $gate = 'core_median_regression_max_5_percent'
            $passed = Test-TreeppRatio -Candidate $candidateMedian -Baseline $baselineMedian -AllowedNumerator 105 -AllowedDenominator 100
        }
        elseif ($caseName -eq 'deep_disk_usage_level') {
            $gate = 'median_improvement_15_and_peak_improvement_20_percent'
            $passed = (
                (Test-TreeppRatio -Candidate $candidateMedian -Baseline $baselineMedian -AllowedNumerator 85 -AllowedDenominator 100) -and
                (Test-TreeppRatio -Candidate $candidatePeak -Baseline $baselinePeak -AllowedNumerator 80 -AllowedDenominator 100) -and
                $HiddenNodeConstructions -eq 0
            )
        }
        elseif ($caseName -eq 'gitignore_dense') {
            $gate = 'median_improvement_10_percent'
            $passed = Test-TreeppRatio -Candidate $candidateMedian -Baseline $baselineMedian -AllowedNumerator 90 -AllowedDenominator 100
        }
        else {
            $gate = 'observation_only'
            $passed = $true
        }

        $caseReports.Add([PSCustomObject][ordered]@{
                case                                    = $caseName
                gate                                    = $gate
                baseline_median_ns                      = [uint64] $baselineMedian
                candidate_median_ns                     = [uint64] $candidateMedian
                baseline_p95_peak_working_set_bytes     = [uint64] $baselinePeak
                candidate_p95_peak_working_set_bytes    = [uint64] $candidatePeak
                passed                                  = [bool] $passed
            })
    }
    $requiredReports = @(
        $caseReports | Where-Object { $_.gate -ne 'observation_only' }
    )
    return [PSCustomObject][ordered]@{
        schema                                = 'treepp.benchmark.gates.v1'
        passed                                = [bool] (
            $HiddenNodeConstructions -eq 0 -and
            @($requiredReports | Where-Object { -not $_.passed }).Count -eq 0
        )
        candidate_hidden_node_constructions   = [uint64] $HiddenNodeConstructions
        cases                                 = $caseReports.ToArray()
    }
}

function Remove-TreeppBenchmarkSession {
    param(
        [Parameter(Mandatory = $true)][string] $SessionRoot,
        [Parameter(Mandatory = $true)][string] $Repository
    )

    $resolvedSession = [System.IO.Path]::GetFullPath($SessionRoot)
    $temporaryRoot = [System.IO.Path]::GetFullPath(
        [System.IO.Path]::GetTempPath()
    ).TrimEnd([System.IO.Path]::DirectorySeparatorChar) +
        [System.IO.Path]::DirectorySeparatorChar
    if (
        -not $resolvedSession.StartsWith(
            $temporaryRoot,
            [System.StringComparison]::OrdinalIgnoreCase
        ) -or
        -not [System.IO.Path]::GetFileName($resolvedSession).StartsWith(
            'treepp-1.0.0-benchmark-',
            [System.StringComparison]::Ordinal
        )
    ) {
        throw "Refusing to clean unexpected benchmark session '$resolvedSession'."
    }

    foreach ($worktreeName in @('baseline', 'candidate')) {
        $worktree = [System.IO.Path]::Combine($resolvedSession, $worktreeName)
        if ([System.IO.Directory]::Exists($worktree)) {
            try {
                Invoke-TreeppTool -FileName 'git' -ArgumentList @(
                    'worktree', 'remove', '--force', $worktree
                ) -WorkingDirectory $Repository | Out-Null
            }
            catch {
                Write-Warning "Could not unregister benchmark worktree '$worktree': $_"
            }
        }
    }
    if ([System.IO.Directory]::Exists($resolvedSession)) {
        [System.IO.Directory]::Delete($resolvedSession, $true)
    }
}

if ($BaselineCommit -ne $PinnedBaseline) {
    throw "BaselineCommit must be exactly '$PinnedBaseline'."
}

$resolvedRepository = [System.IO.Path]::GetFullPath($RepositoryRoot)
if (-not [System.IO.Directory]::Exists($resolvedRepository)) {
    throw "Repository root does not exist: '$resolvedRepository'."
}
$resolvedEvidence = [System.IO.Path]::GetFullPath($EvidenceRoot)
$rawDirectory = [System.IO.Path]::GetFullPath(
    [System.IO.Path]::Combine($resolvedEvidence, 'raw')
)
$evidencePrefix = $resolvedEvidence.TrimEnd(
    [System.IO.Path]::DirectorySeparatorChar,
    [System.IO.Path]::AltDirectorySeparatorChar
) + [System.IO.Path]::DirectorySeparatorChar
if (-not $rawDirectory.StartsWith(
        $evidencePrefix,
        [System.StringComparison]::OrdinalIgnoreCase
    )) {
    throw "Raw output directory escapes requested evidence root '$resolvedEvidence'."
}

$resolvedCandidate = (
    Invoke-TreeppTool -FileName 'git' -ArgumentList @(
        'rev-parse', '--verify', "$CandidateCheckpoint`^{commit}"
    ) -WorkingDirectory $resolvedRepository
).Stdout.Trim()
if ($resolvedCandidate -ne $CandidateCheckpoint) {
    throw "Candidate checkpoint provenance mismatch: '$resolvedCandidate'."
}
Invoke-TreeppTool -FileName 'git' -ArgumentList @(
    'merge-base', '--is-ancestor', $BaselineCommit, $CandidateCheckpoint
) -WorkingDirectory $resolvedRepository | Out-Null

$digestScript = [System.IO.Path]::Combine(
    $resolvedRepository,
    'scripts',
    'Get-TreeppBuildInputDigest.ps1'
)
if (-not [System.IO.File]::Exists($digestScript)) {
    throw "Build-input digest helper does not exist: '$digestScript'."
}

$currentHead = (
    Invoke-TreeppTool -FileName 'git' -ArgumentList @('rev-parse', 'HEAD') -WorkingDirectory $resolvedRepository
).Stdout.Trim()
if ($currentHead -eq $CandidateCheckpoint) {
    $buildInputStatus = (
        Invoke-TreeppTool -FileName 'git' -ArgumentList @(
            'status',
            '--porcelain=v1',
            '--untracked-files=no',
            '--',
            'Cargo.toml',
            'Cargo.lock',
            'src',
            '.cargo',
            'build.rs',
            ':(glob)rust-toolchain*'
        ) -WorkingDirectory $resolvedRepository
    ).Stdout
    if (-not [string]::IsNullOrWhiteSpace($buildInputStatus)) {
        throw 'Candidate build inputs differ from the requested checkpoint.'
    }
    $currentDigest = & $digestScript -RepositoryRoot $resolvedRepository
    if ($currentDigest -ne $BuildInputDigest) {
        throw "Current candidate build-input digest '$currentDigest' does not match '$BuildInputDigest'."
    }
}
elseif ($WhatIf) {
    throw 'WhatIf requires RepositoryRoot HEAD to equal CandidateCheckpoint.'
}

Write-Host "treepp 1.0.0 benchmark plan"
Write-Host "baseline commit:     $BaselineCommit"
Write-Host "candidate checkpoint: $CandidateCheckpoint"
Write-Host "build-input digest:   $BuildInputDigest"
Write-Host "target:               $TargetTriple"
Write-Host "warmups:              $WarmupCount per implementation/case"
Write-Host "samples:              $SampleCountPerSide per implementation/case (fixed ABBA)"
Write-Host "evidence root:        $resolvedEvidence"
Write-Host "cases:                $($RequiredCases -join ', ')"

if ($WhatIf) {
    Write-Host 'WhatIf: no worktrees, fixtures, builds, samples, or artifacts were created.'
    return
}

if ([System.IO.Directory]::Exists($rawDirectory)) {
    $existing = @(
        [System.IO.Directory]::EnumerateFileSystemEntries($rawDirectory)
    )
    if ($existing.Count -gt 0) {
        throw "Raw evidence directory is not empty: '$rawDirectory'."
    }
}
else {
    [System.IO.Directory]::CreateDirectory($rawDirectory) | Out-Null
}

foreach ($name in @(
        'RUSTFLAGS',
        'CARGO_ENCODED_RUSTFLAGS',
        'CARGO_PROFILE_RELEASE_LTO',
        'CARGO_PROFILE_RELEASE_CODEGEN_UNITS',
        'CARGO_PROFILE_RELEASE_OPT_LEVEL'
    )) {
    if (-not [string]::IsNullOrEmpty([System.Environment]::GetEnvironmentVariable($name))) {
        throw "Benchmark environment override '$name' must be unset."
    }
}

$sessionRoot = [System.IO.Path]::Combine(
    [System.IO.Path]::GetTempPath(),
    "treepp-1.0.0-benchmark-$([Guid]::NewGuid().ToString('N'))"
)
[System.IO.Directory]::CreateDirectory($sessionRoot) | Out-Null
$baselineWorktree = [System.IO.Path]::Combine($sessionRoot, 'baseline')
$candidateWorktree = [System.IO.Path]::Combine($sessionRoot, 'candidate')
$targetsRoot = [System.IO.Path]::Combine($sessionRoot, 'targets')
$fixturesRoot = [System.IO.Path]::Combine($sessionRoot, 'fixtures')
$preflightRoot = [System.IO.Path]::Combine($sessionRoot, 'preflight')
[System.IO.Directory]::CreateDirectory($targetsRoot) | Out-Null
[System.IO.Directory]::CreateDirectory($fixturesRoot) | Out-Null
[System.IO.Directory]::CreateDirectory($preflightRoot) | Out-Null

$oldTargetDirectory = [System.Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR')
$oldToolchain = [System.Environment]::GetEnvironmentVariable('RUSTUP_TOOLCHAIN')
try {
    Invoke-TreeppTool -FileName 'git' -ArgumentList @(
        'worktree', 'add', '--detach', $baselineWorktree, $BaselineCommit
    ) -WorkingDirectory $resolvedRepository -Echo | Out-Null
    Invoke-TreeppTool -FileName 'git' -ArgumentList @(
        'worktree', 'add', '--detach', $candidateWorktree, $CandidateCheckpoint
    ) -WorkingDirectory $resolvedRepository -Echo | Out-Null

    $actualCandidateDigest = & $digestScript -RepositoryRoot $candidateWorktree
    if ($actualCandidateDigest -ne $BuildInputDigest) {
        throw "Isolated candidate digest '$actualCandidateDigest' does not match '$BuildInputDigest'."
    }
    $baselineHead = (
        Invoke-TreeppTool -FileName 'git' -ArgumentList @('rev-parse', 'HEAD') -WorkingDirectory $baselineWorktree
    ).Stdout.Trim()
    $candidateHead = (
        Invoke-TreeppTool -FileName 'git' -ArgumentList @('rev-parse', 'HEAD') -WorkingDirectory $candidateWorktree
    ).Stdout.Trim()
    if ($baselineHead -ne $BaselineCommit -or $candidateHead -ne $CandidateCheckpoint) {
        throw 'An isolated benchmark worktree has the wrong commit.'
    }

    [System.Environment]::SetEnvironmentVariable('RUSTUP_TOOLCHAIN', 'stable', 'Process')
    $rustc = (
        Invoke-TreeppTool -FileName 'rustc' -ArgumentList @('-Vv') -WorkingDirectory $resolvedRepository
    ).Stdout.Trim()

    $baselineTarget = [System.IO.Path]::Combine($targetsRoot, 'baseline')
    [System.Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $baselineTarget, 'Process')
    Invoke-TreeppTool -FileName 'cargo' -ArgumentList @(
        'build', '--locked', '--release', '--target', $TargetTriple
    ) -WorkingDirectory $baselineWorktree -Echo | Out-Null

    $candidateTarget = [System.IO.Path]::Combine($targetsRoot, 'candidate')
    [System.Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $candidateTarget, 'Process')
    Invoke-TreeppTool -FileName 'cargo' -ArgumentList @(
        'build', '--locked', '--release', '--target', $TargetTriple
    ) -WorkingDirectory $candidateWorktree -Echo | Out-Null

    $baselineBinary = [System.IO.Path]::Combine(
        $baselineTarget,
        $TargetTriple,
        'release',
        'treepp.exe'
    )
    $candidateBinary = [System.IO.Path]::Combine(
        $candidateTarget,
        $TargetTriple,
        'release',
        'treepp.exe'
    )
    if (-not [System.IO.File]::Exists($baselineBinary) -or -not [System.IO.File]::Exists($candidateBinary)) {
        throw 'A freshly built benchmark binary is missing.'
    }
    $baselineBinaryHash = Get-TreeppSha256 -LiteralPath $baselineBinary
    $candidateBinaryHash = Get-TreeppSha256 -LiteralPath $candidateBinary
    if ($baselineBinaryHash -eq $candidateBinaryHash) {
        throw 'Baseline and candidate binary hashes unexpectedly match.'
    }

    $versionBaselineOut = [System.IO.Path]::Combine($preflightRoot, 'baseline-version.out')
    $versionBaselineErr = [System.IO.Path]::Combine($preflightRoot, 'baseline-version.err')
    $versionCandidateOut = [System.IO.Path]::Combine($preflightRoot, 'candidate-version.out')
    $versionCandidateErr = [System.IO.Path]::Combine($preflightRoot, 'candidate-version.err')
    if (
        (Invoke-TreeppCaptured -Binary $baselineBinary -Arguments @('--version') -WorkingDirectory $baselineWorktree -StdoutPath $versionBaselineOut -StderrPath $versionBaselineErr) -ne 0 -or
        (Invoke-TreeppCaptured -Binary $candidateBinary -Arguments @('--version') -WorkingDirectory $candidateWorktree -StdoutPath $versionCandidateOut -StderrPath $versionCandidateErr) -ne 0
    ) {
        throw 'A version preflight failed.'
    }
    if (
        [System.IO.File]::ReadAllText($versionBaselineOut, $Utf8NoBom) -ne "$ExpectedBaselineVersion`n" -or
        [System.IO.File]::ReadAllText($versionCandidateOut, $Utf8NoBom) -ne "treepp 1.0.0`n" -or
        [System.IO.FileInfo]::new($versionBaselineErr).Length -ne 0 -or
        [System.IO.FileInfo]::new($versionCandidateErr).Length -ne 0
    ) {
        throw 'Version preflight output is not exact.'
    }

    Write-Host 'Creating deterministic benchmark fixtures...'
    $core = New-TreeppCoreFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'core'))
    $deepDu = New-TreeppDeepDiskUsageFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'deep-du'))
    $gitignore = New-TreeppGitignoreFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'gitignore'))
    $wide = New-TreeppWideFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'wide'))
    $deep = New-TreeppDeepFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'deep'))
    $many = New-TreeppManyFilesFixture -Root ([System.IO.Path]::Combine($fixturesRoot, 'many'))

    $caseDefinitions = [System.Collections.Generic.List[object]]::new()
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'streaming_core'; Root = $core.Root
            Arguments = @('/NB', '/NAE', '/NI', '/F', $core.Root)
            ExpectedCount = $core.VisibleWithFiles
        })
    foreach ($threads in @(1, 2, 4, 8, 16, 32)) {
        $caseDefinitions.Add([PSCustomObject]@{
                Case = "batch_t$threads"; Root = $core.Root
                Arguments = @('/NB', '/NAE', '/NI', '/F', '/B', '/T', "$threads", $core.Root)
                ExpectedCount = $core.VisibleWithFiles
            })
    }
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'disk_usage'; Root = $core.Root
            Arguments = @('/NB', '/NAE', '/NI', '/F', '/B', '/T', '8', '/DU', $core.Root)
            ExpectedCount = $core.VisibleWithFiles
        })
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'deep_disk_usage_level'; Root = $deepDu.Root
            Arguments = @('/NB', '/NAE', '/NI', '/B', '/T', '8', '/DU', '/L', '1', $deepDu.Root)
            ExpectedCount = $deepDu.VisibleAtLevelOne
        })
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'gitignore_dense'; Root = $gitignore.Root
            Arguments = @('/NB', '/NAE', '/NI', '/F', '/B', '/T', '8', '/G', $gitignore.Root)
            ExpectedCount = $gitignore.VisibleWithFiles
        })
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'wide'; Root = $wide.Root
            Arguments = @('/NB', '/NAE', '/NI', $wide.Root)
            ExpectedCount = $wide.VisibleDirectories
        })
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'deep'; Root = $deep.Root
            Arguments = @('/NB', '/NAE', '/NI', $deep.Root)
            ExpectedCount = $deep.VisibleDirectories
        })
    $caseDefinitions.Add([PSCustomObject]@{
            Case = 'many_small_files'; Root = $many.Root
            Arguments = @('/NB', '/NAE', '/NI', '/F', $many.Root)
            ExpectedCount = $many.VisibleNodes
        })
    if (
        ($caseDefinitions.Case -join "`n") -ne ($RequiredCases -join "`n") -or
        $caseDefinitions.Count -ne $RequiredCases.Count
    ) {
        throw 'Benchmark case definitions do not match the required ordered case list.'
    }

    $workloadEvidence = [System.Collections.Generic.List[object]]::new()
    foreach ($caseDefinition in $caseDefinitions) {
        Write-Host "Preflight: $($caseDefinition.Case)"
        $baselineOut = [System.IO.Path]::Combine($preflightRoot, "$($caseDefinition.Case)-baseline.out")
        $baselineErr = [System.IO.Path]::Combine($preflightRoot, "$($caseDefinition.Case)-baseline.err")
        $candidateOut = [System.IO.Path]::Combine($preflightRoot, "$($caseDefinition.Case)-candidate.out")
        $candidateErr = [System.IO.Path]::Combine($preflightRoot, "$($caseDefinition.Case)-candidate.err")
        $baselineExit = Invoke-TreeppCaptured -Binary $baselineBinary -Arguments $caseDefinition.Arguments -WorkingDirectory $fixturesRoot -StdoutPath $baselineOut -StderrPath $baselineErr
        $candidateExit = Invoke-TreeppCaptured -Binary $candidateBinary -Arguments $caseDefinition.Arguments -WorkingDirectory $fixturesRoot -StdoutPath $candidateOut -StderrPath $candidateErr
        if ($baselineExit -ne 0 -or $candidateExit -ne 0) {
            throw "$($caseDefinition.Case) preflight returned a nonzero exit code."
        }
        if (
            [System.IO.FileInfo]::new($baselineErr).Length -ne 0 -or
            [System.IO.FileInfo]::new($candidateErr).Length -ne 0
        ) {
            throw "$($caseDefinition.Case) preflight wrote unexpected stderr."
        }
        $baselineOutputHash = Get-TreeppSha256 -LiteralPath $baselineOut
        $candidateOutputHash = Get-TreeppSha256 -LiteralPath $candidateOut
        $baselineCount = Get-TreeppVisibleNodeCount -OutputPath $baselineOut
        $candidateCount = Get-TreeppVisibleNodeCount -OutputPath $candidateOut
        if (
            $baselineOutputHash -ne $candidateOutputHash -or
            $baselineCount -ne $candidateCount -or
            $baselineCount -ne [uint64] $caseDefinition.ExpectedCount
        ) {
            throw (
                "$($caseDefinition.Case) failed output digest or visible-node " +
                "work equivalence: baseline_hash=$baselineOutputHash; " +
                "candidate_hash=$candidateOutputHash; baseline_count=$baselineCount; " +
                "candidate_count=$candidateCount; expected_count=$($caseDefinition.ExpectedCount)."
            )
        }
        $fixtureDigest = Get-TreeppFixtureDigest -Root $caseDefinition.Root
        $workloadDigest = Get-TreeppWorkloadDigest -FixtureDigest $fixtureDigest -Arguments $caseDefinition.Arguments
        $workloadEvidence.Add([PSCustomObject][ordered]@{
                case                            = $caseDefinition.Case
                arguments                       = [string[]] $caseDefinition.Arguments
                fixture_digest                  = $fixtureDigest
                workload_digest                 = $workloadDigest
                baseline_output_digest          = $baselineOutputHash
                candidate_output_digest         = $candidateOutputHash
                baseline_visible_node_count     = [uint64] $baselineCount
                candidate_visible_node_count    = [uint64] $candidateCount
            })
    }

    Write-Host 'Running exact scanner invariant guards...'
    $wrapper = [System.IO.Path]::Combine(
        $candidateWorktree,
        'scripts',
        'run-cargo-test-filter.ps1'
    )
    $invariantTarget = [System.IO.Path]::Combine($targetsRoot, 'invariants')
    [System.Environment]::SetEnvironmentVariable('CARGO_TARGET_DIR', $invariantTarget, 'Process')
    Push-Location $candidateWorktree
    try {
        foreach ($testName in $InvariantTests) {
            & $wrapper -CargoArgs @('--locked', '--lib') -Filter $testName -Exact
            if ($LASTEXITCODE -ne 0) {
                throw "Scanner invariant test failed: $testName"
            }
        }
    }
    finally {
        Pop-Location
    }

    Write-Host 'Running repeated ConPTY streaming-order evidence...'
    [System.Environment]::SetEnvironmentVariable('TREEPP_BASELINE_BIN', $baselineBinary, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_CANDIDATE_BIN', $candidateBinary, 'Process')
    Push-Location $candidateWorktree
    try {
        $conPtyOutput = @(
            & $wrapper -CargoArgs @('--locked', '--test', 'streaming_tty_test') `
                -Filter 'conpty_streaming_order_evidence' -Exact `
                -HarnessArgs @('--ignored', '--nocapture') 2>&1
        )
        $conPtyExit = $LASTEXITCODE
    }
    finally {
        Pop-Location
        [System.Environment]::SetEnvironmentVariable('TREEPP_BASELINE_BIN', $null, 'Process')
        [System.Environment]::SetEnvironmentVariable('TREEPP_CANDIDATE_BIN', $null, 'Process')
    }
    foreach ($line in $conPtyOutput) {
        Write-Host $line.ToString()
    }
    $conPtySuccessCount = @(
        $conPtyOutput |
            Where-Object {
                $_.ToString() -match '^conpty repetition [0-4]: baseline omitted sentinel; candidate rendered sentinel$'
            }
    ).Count
    if ($conPtyExit -ne 0 -or $conPtySuccessCount -ne $ConPtyRepetitions) {
        throw 'ConPTY baseline/candidate ordering evidence was not deterministic.'
    }

    $samples = [System.Collections.Generic.List[object]]::new()
    $schedule = New-TreeppAbbaSchedule
    foreach ($caseDefinition in $caseDefinitions) {
        Write-Host "Warmup: $($caseDefinition.Case)"
        for ($warmup = 0; $warmup -lt $WarmupCount; $warmup++) {
            foreach ($implementation in @('baseline', 'candidate')) {
                $binary = if ($implementation -eq 'baseline') {
                    $baselineBinary
                }
                else {
                    $candidateBinary
                }
                $result = Invoke-TreeppTimed -Binary $binary -Arguments $caseDefinition.Arguments -WorkingDirectory $fixturesRoot
                if ($result.ExitCode -ne 0 -or $result.PeakWorkingSetBytes -eq 0) {
                    throw "$($caseDefinition.Case) $implementation warmup was invalid."
                }
            }
        }

        Write-Host "Sampling: $($caseDefinition.Case)"
        $iteration = @{ baseline = 0; candidate = 0 }
        $workload = $workloadEvidence |
            Where-Object { $_.case -eq $caseDefinition.Case } |
            Select-Object -First 1
        for ($slot = 0; $slot -lt $schedule.Count; $slot++) {
            $implementation = $schedule[$slot]
            $binary = if ($implementation -eq 'baseline') {
                $baselineBinary
            }
            else {
                $candidateBinary
            }
            $result = Invoke-TreeppTimed -Binary $binary -Arguments $caseDefinition.Arguments -WorkingDirectory $fixturesRoot
            $samples.Add([PSCustomObject][ordered]@{
                    case                        = $caseDefinition.Case
                    implementation              = $implementation
                    iteration                  = [uint32] $iteration[$implementation]
                    order_slot                 = [uint32] $slot
                    elapsed_ns                 = [uint64] $result.ElapsedNanoseconds
                    peak_working_set_bytes     = [uint64] $result.PeakWorkingSetBytes
                    exit_code                  = [int] $result.ExitCode
                    workload_digest            = $workload.workload_digest
                })
            $iteration[$implementation]++
        }
    }

    $csvBuilder = [System.Text.StringBuilder]::new()
    [void] $csvBuilder.Append(
        "case,implementation,iteration,order_slot,elapsed_ns,peak_working_set_bytes,exit_code,workload_digest`n"
    )
    foreach ($sample in $samples) {
        [void] $csvBuilder.Append(
            "$($sample.case),$($sample.implementation),$($sample.iteration),$($sample.order_slot),$($sample.elapsed_ns),$($sample.peak_working_set_bytes),$($sample.exit_code),$($sample.workload_digest)`n"
        )
    }
    $samplesPath = [System.IO.Path]::Combine($rawDirectory, 'samples.csv')
    Write-TreeppUtf8 -LiteralPath $samplesPath -Content $csvBuilder.ToString()

    $cpu = try {
        (
            Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop |
                Select-Object -First 1 -ExpandProperty Name
        ).Trim()
    }
    catch {
        "unavailable: $($_.Exception.Message)"
    }
    $memory = try {
        [uint64] (
            Get-CimInstance -ClassName Win32_ComputerSystem -ErrorAction Stop
        ).TotalPhysicalMemory
    }
    catch {
        [uint64] [System.GC]::GetGCMemoryInfo().TotalAvailableMemoryBytes
    }
    $disk = try {
        $driveName = [System.IO.Path]::GetPathRoot($resolvedRepository).TrimEnd('\')
        $logicalDisk = Get-CimInstance -ClassName Win32_LogicalDisk -Filter "DeviceID='$driveName'" -ErrorAction Stop
        "device=$($logicalDisk.DeviceID);filesystem=$($logicalDisk.FileSystem);size=$($logicalDisk.Size);free=$($logicalDisk.FreeSpace)"
    }
    catch {
        "unavailable: $($_.Exception.Message)"
    }
    $antivirus = try {
        $status = Get-MpComputerStatus -ErrorAction Stop
        "engine=$($status.AMEngineVersion);realtime=$($status.RealTimeProtectionEnabled);signature=$($status.AntivirusSignatureVersion)"
    }
    catch {
        "unavailable: $($_.Exception.Message)"
    }
    $environment = [PSCustomObject][ordered]@{
        schema                                  = 'treepp.benchmark.environment.v1'
        baseline_commit                         = $BaselineCommit
        candidate_checkpoint                    = $CandidateCheckpoint
        build_input_digest                      = $BuildInputDigest
        baseline_binary_sha256                  = $baselineBinaryHash
        candidate_binary_sha256                 = $candidateBinaryHash
        baseline_lockfile_sha256                = Get-TreeppSha256 -LiteralPath ([System.IO.Path]::Combine($baselineWorktree, 'Cargo.lock'))
        candidate_lockfile_sha256               = Get-TreeppSha256 -LiteralPath ([System.IO.Path]::Combine($candidateWorktree, 'Cargo.lock'))
        rustc                                   = $rustc
        os                                      = [System.Environment]::OSVersion.VersionString
        cpu                                     = $cpu
        memory_bytes                            = [uint64] $memory
        disk                                    = $disk
        antivirus                               = $antivirus
        warmup_count                            = [uint32] $WarmupCount
        sample_count_per_side                   = [uint32] $SampleCountPerSide
        portable_pty_version                    = '0.9.0'
        conpty_backend                          = 'portable_pty::win::conpty::ConPtySystem'
        conpty_repetitions                      = [uint32] $ConPtyRepetitions
        conpty_baseline_sentinel_observations   = [uint32] 0
        conpty_candidate_sentinel_observations  = [uint32] $ConPtyRepetitions
        invariant_tests                         = [string[]] $InvariantTests
        workloads                               = $workloadEvidence.ToArray()
    }
    $environmentPath = [System.IO.Path]::Combine($rawDirectory, 'environment.json')
    Write-TreeppJson -LiteralPath $environmentPath -InputObject $environment

    $gateReport = Get-TreeppGateReport -Samples $samples.ToArray() -HiddenNodeConstructions 0
    $gateReportPath = [System.IO.Path]::Combine($rawDirectory, 'gate-report.json')
    Write-TreeppJson -LiteralPath $gateReportPath -InputObject $gateReport

    $artifacts = [ordered]@{}
    foreach ($artifactName in @('environment.json', 'gate-report.json', 'samples.csv')) {
        $artifacts[$artifactName] = Get-TreeppSha256 -LiteralPath (
            [System.IO.Path]::Combine($rawDirectory, $artifactName)
        )
    }
    $artifactManifest = [PSCustomObject][ordered]@{
        schema      = 'treepp.benchmark.artifacts.v1'
        artifacts   = $artifacts
    }
    Write-TreeppJson -LiteralPath ([System.IO.Path]::Combine($rawDirectory, 'artifact-manifest.json')) -InputObject $artifactManifest

    Write-Host 'Validating raw evidence with the ignored Rust validator...'
    [System.Environment]::SetEnvironmentVariable('TREEPP_BASELINE_BIN', $baselineBinary, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_CANDIDATE_BIN', $candidateBinary, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_EVIDENCE_DIR', $resolvedEvidence, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_BASELINE_COMMIT', $BaselineCommit, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_CANDIDATE_CHECKPOINT', $CandidateCheckpoint, 'Process')
    [System.Environment]::SetEnvironmentVariable('TREEPP_BUILD_INPUT_DIGEST', $BuildInputDigest, 'Process')
    Push-Location $candidateWorktree
    try {
        & $wrapper -CargoArgs @('--locked', '--test', 'performance_test') `
            -Filter 'validate_release_evidence' -Exact `
            -HarnessArgs @('--ignored', '--nocapture')
        if ($LASTEXITCODE -ne 0) {
            throw 'Rust release-evidence validator rejected the raw artifacts.'
        }
    }
    finally {
        Pop-Location
    }

    Write-Host "Evidence accepted: $rawDirectory"
    Write-Host "baseline binary SHA-256:  $baselineBinaryHash"
    Write-Host "candidate binary SHA-256: $candidateBinaryHash"
}
finally {
    foreach ($name in @(
            'TREEPP_BASELINE_BIN',
            'TREEPP_CANDIDATE_BIN',
            'TREEPP_EVIDENCE_DIR',
            'TREEPP_BASELINE_COMMIT',
            'TREEPP_CANDIDATE_CHECKPOINT',
            'TREEPP_BUILD_INPUT_DIGEST'
        )) {
        [System.Environment]::SetEnvironmentVariable($name, $null, 'Process')
    }
    [System.Environment]::SetEnvironmentVariable(
        'CARGO_TARGET_DIR',
        $oldTargetDirectory,
        'Process'
    )
    [System.Environment]::SetEnvironmentVariable(
        'RUSTUP_TOOLCHAIN',
        $oldToolchain,
        'Process'
    )
    Remove-TreeppBenchmarkSession -SessionRoot $sessionRoot -Repository $resolvedRepository
}
