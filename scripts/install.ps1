# Install the Leep CLI (leep.exe) and MCP server (leep-mcp.exe) on Windows
# from a prebuilt release, checked against the release manifest's SHA-256.
#
#   irm <release site>/install.ps1 | iex
#   & .\install.ps1 [-To VERSION] [-Dir DIR] [-From URL]
#
# Environment (parameters win):
#   LEEP_RELEASES_URL  release site (default https://leep.sidian.dev/dl/v1/releases)
#   LEEP_INSTALL_DIR   where the binaries go (default %LOCALAPPDATA%\Programs\leep\bin)
#   LEEP_VERSION       a release such as 0.2.0 (default: the latest)
#   LEEP_TOKEN         sent as a bearer token to the release site's own host
#                      while that site is private; never to any other host
#   LEEP_TARGET        override the detected Rust target triple
#
# Needs Windows 10 1803 or later (for tar.exe) and PowerShell 5.1 or later.
# Without a prebuilt archive for this machine it prints how to build from
# source with cargo instead.
param(
    [string]$To = $env:LEEP_VERSION,
    [string]$Dir = $env:LEEP_INSTALL_DIR,
    [string]$From = $env:LEEP_RELEASES_URL
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Fail([string]$msg) {
    Write-Host "install.ps1: $msg" -ForegroundColor Red
    throw "install.ps1: $msg"
}

function FromSource {
    Write-Host ""
    Write-Host "Build from source instead (needs Rust, https://rustup.rs, and the Visual Studio C++ build tools):"
    Write-Host "  cargo install --locked --git <leep repository URL> leep-cli leep-mcp"
    Fail "no prebuilt Leep for this machine"
}

if (-not $From) { $From = 'https://leep.sidian.dev/dl/v1/releases' }
$From = $From.TrimEnd('/')
if (-not $Dir) {
    $root = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME '.local' }
    $Dir = Join-Path $root 'Programs\leep\bin'
}
if ($To) { $To = $To.TrimStart('v') }

$exe = if ($IsWindows -eq $false) { '' } else { '.exe' }
if ($env:LEEP_TARGET) {
    $targets = @($env:LEEP_TARGET)
} else {
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    switch ($arch) {
        'AMD64' { $targets = @('x86_64-pc-windows-msvc') }
        # Windows on Arm runs x64 binaries too.
        'ARM64' { $targets = @('aarch64-pc-windows-msvc', 'x86_64-pc-windows-msvc') }
        default { Write-Host "install.ps1: no prebuilt Leep for $arch."; FromSource }
    }
}

$siteHost = ([Uri]$From).GetLeftPart([UriPartial]::Authority)
function Fetch([string]$url, [string]$out) {
    $headers = @{}
    if ($env:LEEP_TOKEN -and ([Uri]$url).GetLeftPart([UriPartial]::Authority) -eq $siteHost) {
        $headers['Authorization'] = "Bearer $($env:LEEP_TOKEN)"
    }
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $out -Headers $headers
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("leep-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $manifestUrl = if ($To) { "$From/$To/manifest.json" } else { "$From/manifest.json" }
    try { Fetch $manifestUrl (Join-Path $tmp 'manifest.json') }
    catch { Fail "cannot download $manifestUrl ($($_.Exception.Message)); a private site needs LEEP_TOKEN" }
    $m = Get-Content -Raw (Join-Path $tmp 'manifest.json') | ConvertFrom-Json
    if ($m.schema -ne 1) { Fail "$manifestUrl is not a release manifest this installer reads; get the latest install.ps1" }

    $target = $null
    foreach ($t in $targets) {
        if ($m.targets.PSObject.Properties.Name -contains $t) { $target = $t; break }
    }
    if (-not $target) {
        Write-Host "install.ps1: release $($m.version) has no prebuilt Leep for this machine (tried: $($targets -join ', '))."
        FromSource
    }
    $art = $m.targets.$target
    if ($art.sha256 -notmatch '^[0-9a-fA-F]{64}$') { Fail "the manifest entry for $target is damaged" }
    $url = [Uri]::new([Uri]$manifestUrl, [string]$art.url).AbsoluteUri

    Write-Host "Downloading Leep $($m.version) for $target"
    $archive = Join-Path $tmp 'leep.tar.gz'
    Fetch $url $archive
    $got = (Get-FileHash -Algorithm SHA256 $archive).Hash.ToLowerInvariant()
    $want = ([string]$art.sha256).ToLowerInvariant()
    if ($got -ne $want) {
        Fail "checksum mismatch for ${url}: the manifest says $want, the download is $got; nothing was installed"
    }

    $x = Join-Path $tmp 'x'
    New-Item -ItemType Directory -Path $x | Out-Null
    & tar -xzf $archive -C $x
    if ($LASTEXITCODE -ne 0) { Fail "cannot unpack $url (tar.exe needs Windows 10 1803 or later)" }
    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    foreach ($b in @('leep', 'leep-mcp')) {
        $src = Get-ChildItem -Path $x -Recurse -File -Filter "$b$exe" | Select-Object -First 1
        if (-not $src) { Fail "the archive has no $b$exe" }
        $dest = Join-Path $Dir "$b$exe"
        $new = Join-Path $Dir ".$b$exe.new"
        Copy-Item -Force $src.FullName $new
        # A running .exe cannot be replaced, only renamed: move it aside.
        if (Test-Path $dest) {
            Remove-Item -Force -ErrorAction SilentlyContinue "$dest.old"
            Move-Item -Force $dest "$dest.old"
        }
        Move-Item -Force $new $dest
        if ($IsWindows -eq $false) { & chmod 755 $dest }
        Remove-Item -Force -ErrorAction SilentlyContinue "$dest.old"
    }
    Write-Host "Installed leep and leep-mcp $($m.version) into $Dir"
    & (Join-Path $Dir "leep$exe") --version

    $sep = [IO.Path]::PathSeparator
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ((($env:Path -split $sep) -notcontains $Dir) -and (($userPath -split $sep) -notcontains $Dir)) {
        Write-Host ""
        Write-Host "$Dir is not on your PATH. Add it for your user (then open a new terminal):"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', `"$Dir;`" + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
    }
    Write-Host "Upgrade later with ``leep upgrade``."
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmp
}
