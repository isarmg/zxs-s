param([Parameter(Mandatory)][string]$Binary)

$ErrorActionPreference = 'Stop'
$imports = & llvm-objdump.exe -p $Binary
if ($LASTEXITCODE -ne 0 -or -not ($imports -match '^\s*DLL Name:')) {
    throw "Could not read the PE imports of $Binary."
}
$runtime = $imports -match '^\s*DLL Name:\s+(?:vcruntime|msvcp|concrt)\d+\w*\.dll\s*$'
if ($runtime) {
    throw "Unexpected Visual C++ runtime imports in ${Binary}: $($runtime -join ', ')"
}
