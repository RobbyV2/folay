$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = "RobbyV2/folay"
$InstallDir = if ($env:FOLAY_INSTALL_DIR) { $env:FOLAY_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\folay" }

$ProcArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$Arch = switch ($ProcArch) {
    "ARM64" { "aarch64-windows" }
    "AMD64" { "x86_64-windows" }
    default { throw "Unsupported Windows architecture: $ProcArch" }
}

$Tag = if ($env:FOLAY_VERSION) { $env:FOLAY_VERSION } else { "@VERSION@" }
if ($Tag.StartsWith("@")) {
    $Tag = (Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest").tag_name
}
if (-not $Tag) { throw "Failed to resolve latest release tag for $Repo" }
$Version = $Tag.TrimStart("v")
$Archive = "folay-$Version-$Arch.zip"
$BaseUrl = "https://github.com/$Repo/releases/download/$Tag"

$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("folay-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $Tmp | Out-Null
try {
    $ArchivePath = Join-Path $Tmp $Archive
    $SumsPath = Join-Path $Tmp "SHA256SUMS.txt"
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath

    $Expected = (Get-Content $SumsPath | Where-Object { $_ -match "\s+$([regex]::Escape($Archive))$" } | Select-Object -First 1) -split "\s+" | Select-Object -First 1
    if (-not $Expected) { throw "Checksum not found for $Archive" }
    $Actual = (Get-FileHash -Algorithm SHA256 -Path $ArchivePath).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected.ToLowerInvariant()) { throw "Checksum mismatch for $Archive" }

    Expand-Archive -Path $ArchivePath -DestinationPath $Tmp -Force
    $Binary = Join-Path $Tmp "folay.exe"
    if ((& $Binary --version) -ne "folay $Version") { throw "Cannot run folay $Version on this machine" }
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item (Join-Path $Tmp "LICENSE") (Join-Path $InstallDir "folay.LICENSE") -Force
    Copy-Item $Binary (Join-Path $InstallDir "folay.exe") -Force

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $UserPath) { $UserPath = "" }
    if (($UserPath -split ";") -notcontains $InstallDir) {
        $NewPath = if ($UserPath.TrimEnd(";")) { "$($UserPath.TrimEnd(';'));$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
    }
    Write-Host "Installed folay $Version to $(Join-Path $InstallDir 'folay.exe')"
} finally {
    Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}
