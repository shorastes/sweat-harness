# Helper build script for Windows x86_64-pc-windows-gnu without MSYS2 gcc/as.
# Uses rustup's bundled LLVM tools (rust-lld.exe + llvm-ar.exe multi-call llvm-dlltool.exe).
param(
  [switch]$Release,
  [switch]$Test
)

$ErrorActionPreference = "Stop"
$llvmBin = (Get-ChildItem "$env:USERPROFILE\.rustup\toolchains" -Recurse -Filter "rust-lld.exe" -ErrorAction SilentlyContinue | Select-Object -First 1).DirectoryName
if (-not $llvmBin) {
  throw "Could not locate rust-lld.exe inside rustup toolchains."
}

$shimDir = Join-Path $PSScriptRoot "..\.sweat-tmp\bin"
New-Item -ItemType Directory -Force -Path $shimDir | Out-Null
$dlltool = Join-Path $shimDir "llvm-dlltool.exe"
if (-not (Test-Path $dlltool)) {
  Copy-Item (Join-Path $llvmBin "llvm-ar.exe") $dlltool -Force
}

$env:PATH = "$shimDir;$llvmBin;$env:PATH"
$env:RUSTFLAGS = "-C linker=rust-lld.exe -C dlltool=$dlltool"

Push-Location (Join-Path $PSScriptRoot "..")
try {
  if ($Test) {
    cargo test -- --nocapture
  } elseif ($Release) {
    cargo build --release
  } else {
    cargo build
  }
  if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
  Pop-Location
}
