[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string[]] $CargoArgs,

    [Parameter(Mandatory = $true)]
    [ValidateNotNullOrEmpty()]
    [string] $Filter,

    [switch] $Exact,

    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]] $HarnessArgs = @()
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$listHarnessArguments = @('--list') + $HarnessArgs
$listArguments = @('test') + $CargoArgs + @('--') + $listHarnessArguments
$listOutput = @(& cargo @listArguments)
$listExitCode = $LASTEXITCODE

foreach ($line in $listOutput) {
    Write-Host $line.ToString()
}

if ($listExitCode -ne 0) {
    throw "Cargo test listing failed with exit code $listExitCode."
}

$escapedFilter = [regex]::Escape($Filter)
$listPattern = if ($Exact) {
    "^${escapedFilter}: test$"
}
else {
    "^.*${escapedFilter}.*: test$"
}

$matchCount = @(
    $listOutput | Where-Object { $_.ToString() -cmatch $listPattern }
).Count

if ($Exact -and $matchCount -ne 1) {
    throw "Expected exactly one listed test for exact filter '$Filter'; found $matchCount."
}

if (-not $Exact -and $matchCount -eq 0) {
    throw "No listed tests matched filter '$Filter'."
}

$testHarnessArguments = @()
if ($Exact) {
    $testHarnessArguments += '--exact'
}
$testHarnessArguments += $HarnessArgs

$testArguments = @('test') + $CargoArgs + @($Filter, '--') + $testHarnessArguments
& cargo @testArguments
exit $LASTEXITCODE
