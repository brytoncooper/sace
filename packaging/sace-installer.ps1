# SACE installer for Windows.
# Usage:
#   irm https://sace.sh/install.ps1 | iex
#
# Optional environment variables:
#   SACE_HOME              Install root (default: "$HOME\.sace"; binaries go in "$SACE_HOME\bin")
#   SACE_VERSION           Specific release tag, e.g. "v0.1.0" (default: latest release)
#   SACE_RELEASE_BASE_URL  Override download base URL (for mirrors or local testing)
#   SACE_NO_MODIFY_PATH    Set to "1" to skip updating User PATH

$ErrorActionPreference = "Stop"

$Repo = "sace-dev/sace"
$Binaries = @("sace.exe", "sace-server.exe", "sace-adapter-rs.exe", "sace-adapter-lean.exe")

function Write-Info {
    param([string]$Message)
    Write-Host "sace-installer: $Message"
}

function Get-TargetTriple {
    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    switch ($arch) {
        "X64" { return "x86_64-pc-windows-msvc" }
        default { throw "Unsupported Windows architecture: $arch (currently supported: X64)" }
    }
}

function Add-ToUserPath {
    param([string]$BinDir)
    if ($env:SACE_NO_MODIFY_PATH -eq "1") {
        return
    }
    $currentUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($currentUserPath)) {
        $entries = $currentUserPath -split ";" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $normalizedTarget = $BinDir.TrimEnd("\")
    $alreadyPresent = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd("\").Equals($normalizedTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
            $alreadyPresent = $true
            break
        }
    }
    if (-not $alreadyPresent) {
        $newPath = if ($entries.Count -gt 0) { ($entries + $BinDir) -join ";" } else { $BinDir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Info "added $BinDir to User PATH"
    }
    if (-not (($env:Path -split ";") -contains $BinDir)) {
        $env:Path = "$BinDir;$env:Path"
    }
}

function Install-Sace {
    if ([Net.ServicePointManager]::SecurityProtocol -band [Net.SecurityProtocolType]::Tls12) {
        # TLS 1.2+ already enabled
    } else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }

    $target = Get-TargetTriple
    $saceHome = if (-not [string]::IsNullOrWhiteSpace($env:SACE_HOME)) { $env:SACE_HOME } else { Join-Path $HOME ".sace" }
    $binDir = Join-Path $saceHome "bin"

    if (-not [string]::IsNullOrWhiteSpace($env:SACE_RELEASE_BASE_URL)) {
        $baseUrl = $env:SACE_RELEASE_BASE_URL.TrimEnd("/")
    } elseif (-not [string]::IsNullOrWhiteSpace($env:SACE_VERSION)) {
        $version = if ($env:SACE_VERSION.StartsWith("v")) { $env:SACE_VERSION } else { "v$($env:SACE_VERSION)" }
        $baseUrl = "https://github.com/$Repo/releases/download/$version"
    } else {
        $baseUrl = "https://github.com/$Repo/releases/latest/download"
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("sace-installer-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

    try {
        $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
        Write-Info "fetching release manifest for $target..."
        Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing

        $suffix = "-$target.zip"
        $expectedSha = $null
        $archiveName = $null

        foreach ($rawLine in (Get-Content -Path $sumsPath)) {
            $line = $rawLine.Trim()
            if ([string]::IsNullOrWhiteSpace($line)) { continue }
            if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
                $candidateSha = $Matches[1].ToLowerInvariant()
                $candidateFile = [System.IO.Path]::GetFileName($Matches[2].Trim())
                if ($candidateFile.StartsWith("sace-") -and $candidateFile.EndsWith($suffix)) {
                    $expectedSha = $candidateSha
                    $archiveName = $candidateFile
                    break
                }
            }
        }

        if (-not $archiveName -or -not $expectedSha) {
            throw "No release archive for target '$target' found in $baseUrl/SHA256SUMS.txt"
        }

        $archivePath = Join-Path $tmpDir $archiveName
        Write-Info "downloading $archiveName..."
        Invoke-WebRequest -Uri "$baseUrl/$archiveName" -OutFile $archivePath -UseBasicParsing

        $actualSha = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualSha -ne $expectedSha) {
            throw "SHA-256 verification failed for ${archiveName}: expected $expectedSha, got $actualSha"
        }
        Write-Info "SHA-256 verified ($expectedSha)"

        $extractDir = Join-Path $tmpDir "extract"
        Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

        New-Item -ItemType Directory -Path $binDir -Force | Out-Null
        $installed = 0
        foreach ($bin in $Binaries) {
            $found = Get-ChildItem -Path $extractDir -Filter $bin -Recurse -File | Select-Object -First 1
            if (-not $found) {
                if ($bin -eq "sace.exe" -or $bin -eq "sace-server.exe") {
                    throw "Required binary '$bin' missing from $archiveName"
                }
                continue
            }
            Copy-Item -Path $found.FullName -Destination (Join-Path $binDir $bin) -Force
            $installed++
        }

        Add-ToUserPath -BinDir $binDir

        Write-Info "installed $installed binaries into $binDir"
        Write-Host ""
        Write-Host "Next steps:"
        Write-Host "  sace up"
        Write-Host "  sace doctor"
    } finally {
        if (Test-Path $tmpDir) {
            Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

Install-Sace
