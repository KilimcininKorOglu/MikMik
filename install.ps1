# Installer for dario (claude-rust native Rust build) on Windows.
#
# Usage:
#   irm https://raw.githubusercontent.com/dario-codes/dario/main/install.ps1 | iex
#
# Parameters (or env vars):
#   -Version <tag>      Release tag to install (default: latest; env: DARIO_VERSION)
#   -Dir <path>         Install directory (default: $env:LOCALAPPDATA\dario\bin; env: DARIO_INSTALL_DIR)
#   -AliasClaude        Also launch dario when running 'claude' without prompting (env: DARIO_ALIAS_CLAUDE=1)
#   -NoAliasClaude      Install 'dario' only; skip the 'claude' prompt (env: DARIO_ALIAS_CLAUDE=0)
#   -Local <path>       Install from a local .exe instead of downloading
#   -Uninstall          Remove dario and restore any backed-up claude.exe

[CmdletBinding()]
param(
  [string]$Version = $(if ($env:DARIO_VERSION) { $env:DARIO_VERSION } else { "latest" }),
  [string]$Dir = $(if ($env:DARIO_INSTALL_DIR) { $env:DARIO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "dario\bin" }),
  [switch]$AliasClaude,
  [switch]$NoAliasClaude,
  [string]$Local = "",
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

$Repo = if ($env:DARIO_REPO) { $env:DARIO_REPO } else { "dario-codes/dario" }
$BinName = "dario.exe"
$AliasName = "claude.exe"
$BackupName = "claude.claude-code.bak.exe"
$Dest = Join-Path $Dir $BinName
$AliasDest = Join-Path $Dir $AliasName
$BackupDest = Join-Path $Dir $BackupName
$MarkerPath = Join-Path $Dir ".claude-managed-by-dario"

if ($Uninstall) {
  if (Test-Path $Dest) {
    Remove-Item -Force $Dest
    Write-Host "Removed $Dest"
  } else {
    Write-Host "$Dest is not installed."
  }
  if (Test-Path $MarkerPath) {
    if (Test-Path $AliasDest) { Remove-Item -Force $AliasDest }
    Remove-Item -Force $MarkerPath
    Write-Host "Removed $AliasDest"
    if (Test-Path $BackupDest) {
      Move-Item -Force $BackupDest $AliasDest
      Write-Host "Restored original claude.exe from $BackupDest"
    }
  }
  return
}

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
$Stage = Join-Path $Dir (".dario.tmp." + $PID + ".exe")

if ($Local) {
  if (-not (Test-Path $Local)) { throw "Local binary not found: $Local" }
  Copy-Item -Force $Local $Stage
  Move-Item -Force $Stage $Dest
  Write-Host "Installed dario from $Local -> $Dest"
} else {
  $Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
  $Platform = switch ($Arch) {
    "arm64" { "win32-arm64" }
    "x64"   { "win32-x64" }
    default { throw "Unsupported Windows architecture: $Arch" }
  }
  $Asset = "claude-$Platform.exe"
  $BaseUrl = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
  } else {
    $Tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
    "https://github.com/$Repo/releases/download/$Tag"
  }

  Write-Host "Installing dario ($Platform, $Version) -> $Dest"
  $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("dario-install-" + [Guid]::NewGuid().ToString("N"))
  New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
  try {
    $SumsPath = Join-Path $TmpDir "SHA256SUMS"
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS" -OutFile $SumsPath
    $Expected = $null
    foreach ($Line in Get-Content $SumsPath) {
      if ($Line -match '^([0-9a-fA-F]{64})\s+(.+)$' -and $Matches[2].Trim() -eq $Asset) {
        $Expected = $Matches[1].ToLowerInvariant()
        break
      }
    }
    if (-not $Expected) { throw "No checksum for $Asset in SHA256SUMS" }

    $DlPath = Join-Path $TmpDir $Asset
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Asset" -OutFile $DlPath
    $Actual = (Get-FileHash -Algorithm SHA256 -Path $DlPath).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
      throw "Checksum mismatch for $Asset (expected $Expected, got $Actual)"
    }
    Move-Item -Force $DlPath $Stage
    Move-Item -Force $Stage $Dest
    Write-Host "Installed dario -> $Dest (sha256 verified)"
  } finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
  }
}

# Ensure $Dir is in the user's PATH.
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$Parts = if ($UserPath) { $UserPath -split ";" | Where-Object { $_ } } else { @() }
if ($Parts -notcontains $Dir) {
  $NewPath = (@($Dir) + $Parts) -join ";"
  [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
  $env:Path = "$Dir;$env:Path"
  Write-Host "Added $Dir to your user PATH."
}

# Optional: also launch dario when running 'claude' (replaces Claude Code).
$WantAlias = $false
$EnvAlias = $env:DARIO_ALIAS_CLAUDE
if ($AliasClaude -or $EnvAlias -in @("1", "true", "yes", "y")) {
  $WantAlias = $true
} elseif ($NoAliasClaude -or $EnvAlias -in @("0", "false", "no", "n")) {
  $WantAlias = $false
} elseif ([Environment]::UserInteractive -and -not [Console]::IsInputRedirected) {
  $Existing = Get-Command claude -ErrorAction SilentlyContinue
  if ($Existing -and $Existing.Source -ne $AliasDest) {
    Write-Host ""
    Write-Host "Existing 'claude' found at: $($Existing.Source)"
  }
  $Answer = Read-Host "Also launch dario when you run 'claude'? (replaces Claude Code) [y/N]"
  if ($Answer -match '^(y|yes)$') {
    $WantAlias = $true
  }
} else {
  Write-Host "Tip: pass -AliasClaude if you also want 'claude' to launch dario."
}

if ($WantAlias) {
  if ((Test-Path $AliasDest) -and -not (Test-Path $MarkerPath)) {
    Move-Item -Force $AliasDest $BackupDest
    Write-Host "Backed up existing $AliasDest -> $BackupDest"
  }
  try {
    New-Item -ItemType HardLink -Path $AliasDest -Target $Dest -Force | Out-Null
  } catch {
    Copy-Item -Force $Dest $AliasDest
  }
  Set-Content -Path $MarkerPath -Value "dario" -NoNewline
  Write-Host "Installed $AliasDest -> dario (running 'claude' now launches dario)"

  $Resolved = Get-Command claude -ErrorAction SilentlyContinue
  if ($Resolved -and $Resolved.Source -ne $AliasDest) {
    Write-Host "Note: '$($Resolved.Source)' appears before '$Dir' in PATH; place '$Dir' first so 'claude' resolves to dario."
  }
  Write-Host "Undo anytime: .\install.ps1 -Uninstall"
}

if ($env:DARIO_NO_STAR -ne "1" -and [Environment]::UserInteractive -and (Get-Command gh -ErrorAction SilentlyContinue)) {
  $null = & gh auth status 2>$null
  if ($LASTEXITCODE -eq 0) {
    $null = & gh api "user/starred/$Repo" 2>$null
    if ($LASTEXITCODE -ne 0) {
      Write-Host ""
      $StarReply = Read-Host "Star $Repo on GitHub? [y/N]"
      if ($StarReply -match '^(y|yes)$') {
        $null = & gh api -X PUT "user/starred/$Repo" 2>$null
        if ($LASTEXITCODE -eq 0) {
          Write-Host "Starred $Repo — thank you!"
        }
      }
    }
  }
}

Write-Host ""
Write-Host "Done. Run 'dario' to start."
