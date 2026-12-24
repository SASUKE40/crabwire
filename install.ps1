# Installs crabwire on Windows:
#
#   irm https://github.com/SASUKE40/crabwire/releases/latest/download/install.ps1 | iex
#
# CRABWIRE_VERSION      release to install, such as 0.1.0 (default: the latest)
# CRABWIRE_INSTALL_DIR  where the program goes (default: %USERPROFILE%\.local\bin)
# CRABWIRE_BASE_URL     replaces https://github.com/SASUKE40/crabwire/releases; https only,
#                       except that a loopback address can use http for tests
#
# Everything is inside one function that the last line calls, so an incomplete download does nothing.
# Errors are thrown, not exits, because "iex" runs this in the caller's own session.

function Install-Crabwire {
    Set-StrictMode -Version 2
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    # Platform
    if ($env:OS -ne 'Windows_NT') {
        throw 'crabwire install: this script is for Windows. On macOS and Linux: curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh'
    }
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    # Windows 11 on ARM64 runs x64 programs.
    if ($arch -notin 'AMD64', 'ARM64') {
        throw "crabwire install: there is no build for the $arch architecture. From source: cargo install --git https://github.com/SASUKE40/crabwire"
    }
    $archive = 'crabwire-x86_64-pc-windows-msvc.zip'

    # Address
    $base = if ($env:CRABWIRE_BASE_URL) { $env:CRABWIRE_BASE_URL.TrimEnd('/') } else { 'https://github.com/SASUKE40/crabwire/releases' }
    if ($base -notmatch '^https://' -and $base -notmatch '^http://(localhost|127\.0\.0\.1|\[::1\])(:[0-9]+)?(/|$)') {
        throw 'crabwire install: CRABWIRE_BASE_URL must use https.'
    }
    $version = if ($env:CRABWIRE_VERSION) { $env:CRABWIRE_VERSION -replace '^v', '' } else { 'latest' }
    if ($version -notmatch '^[0-9A-Za-z.+-]+$') {
        throw 'crabwire install: CRABWIRE_VERSION is not a version number.'
    }
    $from = if ($version -eq 'latest') { "$base/latest/download" } else { "$base/download/v$version" }

    # Destination
    $dir = if ($env:CRABWIRE_INSTALL_DIR) { $env:CRABWIRE_INSTALL_DIR } else { Join-Path $HOME '.local\bin' }
    $dir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($dir)
    $exe = Join-Path $dir 'crabwire.exe'

    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $id = [Guid]::NewGuid().ToString('N')
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "crabwire-$id"
    $staged = Join-Path $dir ".crabwire-$id.exe"
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        # Download and check
        Write-Host "Downloading $archive ($version)"
        $zip = Join-Path $tmp $archive
        $sums = Join-Path $tmp 'SHA256SUMS'
        Invoke-WebRequest -UseBasicParsing -Uri "$from/SHA256SUMS" -OutFile $sums
        Invoke-WebRequest -UseBasicParsing -Uri "$from/$archive" -OutFile $zip
        $want = Get-Content $sums | ForEach-Object {
            $hash, $name = $_ -split '\s+', 2
            if ($name -and $name.TrimStart('*') -ceq $archive) { $hash }
        } | Select-Object -First 1
        if ($want -notmatch '^[0-9A-Fa-f]{64}$') {
            throw "crabwire install: SHA256SUMS has no entry for $archive. Nothing was installed."
        }
        $got = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        if ($got -ne $want) {
            throw "crabwire install: the checksum of $archive does not match (expected $want, got $got). Nothing was installed."
        }
        $out = Join-Path $tmp 'out'
        Expand-Archive -LiteralPath $zip -DestinationPath $out
        $new = Join-Path $out 'crabwire.exe'
        if (-not (Test-Path -LiteralPath $new -PathType Leaf)) {
            throw "crabwire install: $archive does not hold the program."
        }

        # Install: write next to the destination, try it, then rename
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Copy-Item -LiteralPath $new -Destination $staged
        $installed = & $staged --version
        if ($LASTEXITCODE -ne 0) {
            throw 'crabwire install: the downloaded program does not run on this computer. Nothing was installed.'
        }
        # Windows does not overwrite a program that is running, but it can rename it.
        Get-ChildItem -LiteralPath $dir -Filter 'crabwire-old-*.exe' | Remove-Item -Force -ErrorAction SilentlyContinue
        $old = $null
        if (Test-Path -LiteralPath $exe) {
            $old = Join-Path $dir "crabwire-old-$id.exe"
            Move-Item -LiteralPath $exe -Destination $old
        }
        try {
            Move-Item -LiteralPath $staged -Destination $exe
        } catch {
            if ($old) { Move-Item -LiteralPath $old -Destination $exe }
            throw
        }
        if ($old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
    } finally {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Host "Installed $installed at $exe"
    $onPath = $env:Path -split [IO.Path]::PathSeparator | Where-Object { $_ -and $_.TrimEnd('\', '/') -eq $dir.TrimEnd('\', '/') }
    if (-not $onPath) {
        $quoted = $dir -replace "'", "''"
        Write-Host ''
        Write-Host "$dir is not in PATH. Add it, here and for new windows:"
        Write-Host "  `$env:Path = '$quoted;' + `$env:Path"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', '$quoted;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
    }
    Write-Host ''
    Write-Host 'Next:'
    Write-Host '  crabwire up'
}

Install-Crabwire
