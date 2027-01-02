# AnyLink native Rust CLI installer for Windows (x86_64).
# Usage:
#   irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex
#   $env:ANYLINK_VERSION = "v2.0.1"; $env:ANYLINK_INSTALL_DIR = "$env:LOCALAPPDATA\AnyLink\bin"; .\install.ps1

[CmdletBinding()]
param(
    [string]$Version = $(if ($env:ANYLINK_VERSION) { $env:ANYLINK_VERSION } else { "latest" }),
    [string]$InstallDir = $(if ($env:ANYLINK_INSTALL_DIR) { $env:ANYLINK_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "AnyLink\bin" })
)

$ErrorActionPreference = "Stop"
$Repo = "fauzulkc/AnyLink"
$Target = "x86_64-pc-windows-msvc"

# Ensure TLS 1.2 on Windows PowerShell 5.1
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
    # Ignore if TLS 1.2 is already enforced or unavailable
}

function Write-Log {
    param([string]$Message)
    Write-Host "[anylink] $Message"
}

function Resolve-AnyLinkTag {
    param([string]$RequestedVersion)
    if ($RequestedVersion -eq "latest" -or [string]::IsNullOrWhiteSpace($RequestedVersion)) {
        $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
        try {
            $headers = @{ "User-Agent" = "anylink-installer" }
            $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -UseBasicParsing
        } catch {
            throw "Failed to query latest release from GitHub API ($apiUrl). Set `$env:ANYLINK_VERSION='v2.0.1' explicitly if rate-limited. Details: $($_.Exception.Message)"
        }
        if (-not $release.tag_name) {
            throw "Could not parse tag_name from GitHub API response. Set `$env:ANYLINK_VERSION='v2.0.1' explicitly."
        }
        return [string]$release.tag_name
    }

    if ($RequestedVersion.StartsWith("v")) {
        return $RequestedVersion
    }
    return "v$RequestedVersion"
}

function Add-UserPathIdempotent {
    param([string]$Directory)
    $normalizedTarget = $Directory.TrimEnd('\', '/')
    $currentPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ([string]::IsNullOrEmpty($currentPath)) {
        [Environment]::SetEnvironmentVariable("Path", $normalizedTarget, "User")
        $env:Path = "$normalizedTarget;$env:Path"
        Write-Log "Added '$normalizedTarget' to user PATH."
        return
    }

    $entries = $currentPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $exists = $false
    foreach ($entry in $entries) {
        if ($entry.Trim().TrimEnd('\', '/').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $exists = $true
            break
        }
    }

    if (-not $exists) {
        $newPath = ($entries + $normalizedTarget) -join ';'
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Log "Added '$normalizedTarget' to user PATH."
    } else {
        Write-Log "'$normalizedTarget' is already on user PATH."
    }

    $sessionEntries = $env:Path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    $inSession = $false
    foreach ($entry in $sessionEntries) {
        if ($entry.Trim().TrimEnd('\', '/').Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $inSession = $true
            break
        }
    }
    if (-not $inSession) {
        $env:Path = "$normalizedTarget;$env:Path"
    }
}

$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -and $arch -notin @("AMD64", "x86_64")) {
    Write-Log "Warning: Host reports architecture '$arch'. Downloading '$Target' (x86_64) binary."
}

$tag = Resolve-AnyLinkTag -RequestedVersion $Version
$asset = "anylink-$tag-$Target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$tag"

$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("anylink-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

try {
    $archivePath = Join-Path $tempDir $asset
    $sumsPath = Join-Path $tempDir "SHA256SUMS.txt"

    Write-Log "Installing AnyLink $tag ($Target)..."
    Write-Log "Downloading $asset..."
    Invoke-WebRequest -Uri "$baseUrl/$asset" -OutFile $archivePath -UseBasicParsing

    Write-Log "Downloading SHA256SUMS.txt..."
    Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing

    $expected = $null
    foreach ($line in (Get-Content -Path $sumsPath)) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $parts = $line.Trim() -split '\s+', 2
        if ($parts.Length -eq 2) {
            $fileName = $parts[1].TrimStart('*')
            if ($fileName -eq $asset) {
                $expected = $parts[0].ToLowerInvariant()
                break
            }
        }
    }

    if (-not $expected) {
        throw "Checksum entry for '$asset' not found in SHA256SUMS.txt."
    }

    $actual = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 checksum mismatch for '$asset' (expected $expected, got $actual)."
    }
    Write-Log "SHA-256 checksum verified."

    $extractDir = Join-Path $tempDir "extracted"
    Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

    $extractedExe = Join-Path $extractDir "anylink-$tag-$Target\anylink.exe"
    if (-not (Test-Path $extractedExe)) {
        $found = Get-ChildItem -Path $extractDir -Filter "anylink.exe" -Recurse -File | Select-Object -First 1
        if ($found) {
            $extractedExe = $found.FullName
        } else {
            throw "Extracted archive does not contain 'anylink.exe'."
        }
    }

    if (-not (Test-Path $InstallDir)) {
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    }

    $destExe = Join-Path $InstallDir "anylink.exe"
    Copy-Item -Path $extractedExe -Destination $destExe -Force
    Write-Log "Installed to $destExe"

    Add-UserPathIdempotent -Directory $InstallDir

    & $destExe --version
    Write-Log "Restart open terminals if 'anylink' is not yet recognized in them."
} finally {
    if (Test-Path $tempDir) {
        Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
