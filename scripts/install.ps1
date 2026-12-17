$ErrorActionPreference = "Stop"
$Repo = "PerceivingAI/portus-window"
$InstallDir = "$env:LOCALAPPDATA\Programs\PortusWindow"
$SkillsDir = "$env:USERPROFILE\.claude\skills\portus-window"
$AgentsSkillsDir = "$env:USERPROFILE\.agents\skills\portus-window"
$CodexSkillsDir = "$env:USERPROFILE\.codex\skills\portus-window"

Write-Host "==> Installing Portus Window for Windows..." -ForegroundColor Cyan

$ReleaseApi = "https://api.github.com/repos/$Repo/releases/latest"
$Tag = "latest"
try {
    $Release = Invoke-RestMethod -Uri $ReleaseApi -UseBasicParsing
    if ($Release.tag_name) { $Tag = $Release.tag_name }
} catch {
    Write-Host "Note: Falling back to latest release tag"
}

$ZipName = "portus-window-windows-x86_64.zip"
if ($Tag -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
}
$DownloadUrl = "$BaseUrl/$ZipName"
$ChecksumUrl = "$BaseUrl/SHA256SUMS"
$TempDir = Join-Path ([IO.Path]::GetTempPath()) ("portus-window-" + [IO.Path]::GetRandomFileName())
$TempZip = Join-Path $TempDir $ZipName
$TempChecksums = Join-Path $TempDir "SHA256SUMS"

Write-Host "==> Downloading $ZipName ($Tag)..."
try {
    New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $TempZip -UseBasicParsing
    Invoke-WebRequest -Uri $ChecksumUrl -OutFile $TempChecksums -UseBasicParsing

    Write-Host "==> Verifying SHA-256 checksum..."
    $ExpectedHash = $null
    foreach ($Line in Get-Content -Path $TempChecksums) {
        if ($Line -match '^\s*([0-9a-fA-F]{64})\s+(.+?)\s*$') {
            $EntryName = [IO.Path]::GetFileName($Matches[2].Trim())
            if ($EntryName -eq $ZipName) {
                $ExpectedHash = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $ExpectedHash) {
        throw "No SHA-256 checksum entry found for $ZipName in SHA256SUMS"
    }
    $ActualHash = (Get-FileHash -Path $TempZip -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "SHA-256 checksum mismatch for $ZipName (expected $ExpectedHash, got $ActualHash)"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Expand-Archive -Path $TempZip -DestinationPath $InstallDir -Force
} catch {
    throw "Release binary download failed: $($_.Exception.Message)"
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# Update User PATH
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$NormalizedInstall = $InstallDir.TrimEnd('\')
$PathEntries = @()
if (-not [string]::IsNullOrWhiteSpace($UserPath)) {
    $PathEntries = $UserPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
}
$AlreadyPresent = $false
foreach ($Entry in $PathEntries) {
    if ($Entry.Trim().TrimEnd('\').Equals($NormalizedInstall, [StringComparison]::OrdinalIgnoreCase)) {
        $AlreadyPresent = $true
        break
    }
}
if (-not $AlreadyPresent) {
    $NewUserPath = ($PathEntries + $InstallDir) -join ';'
    [Environment]::SetEnvironmentVariable("Path", $NewUserPath, "User")
    $env:PATH = if ([string]::IsNullOrWhiteSpace($env:PATH)) { $InstallDir } else { "$env:PATH;$InstallDir" }
    Write-Host "✓ Added $InstallDir to User PATH" -ForegroundColor Green
}

# Install Agent Skill
if (Test-Path "$InstallDir\skills\portus-window") {
    New-Item -ItemType Directory -Force -Path $SkillsDir | Out-Null
    New-Item -ItemType Directory -Force -Path $AgentsSkillsDir | Out-Null
    New-Item -ItemType Directory -Force -Path $CodexSkillsDir | Out-Null
    Copy-Item -Path "$InstallDir\skills\portus-window\*" -Destination $SkillsDir -Recurse -Force
    Copy-Item -Path "$InstallDir\skills\portus-window\*" -Destination $AgentsSkillsDir -Recurse -Force
    Copy-Item -Path "$InstallDir\skills\portus-window\*" -Destination $CodexSkillsDir -Recurse -Force
    Write-Host "✓ Agent skill installed to $SkillsDir" -ForegroundColor Green
}

Write-Host "`n✓ Portus Window installation complete!" -ForegroundColor Green
Write-Host "Restart your terminal or agent session to use 'portus-window-cli'."
