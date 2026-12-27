# Builds the Manga Lens portable ZIP for Windows x64 from the current commit.
# Everything shipped or run is read from the committed tree, exported to
# .runtime\release-src (scripts/release-source.py), never from the working
# tree; the same commit and the same pinned tools give the same ZIP.
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-windows-release.ps1 [-Payload <Manga-Lens-Local>] [-Output <folder>]
# Needs: Rust (cargo on PATH), Node (extension build and icon), the Windows SDK
# version pinned in packaging\runtime-lock.json (rc.exe), and a pinned
# background payload source (a verified built payload by default; an older
# background-payload.json delivery still works with -Payload).
# Downloads only the pinned Python runtime (22 MB) - and, for a legacy payload, the
# pinned wheels of packaging\runtime-lock.json - over HTTPS, checked by SHA-256.
param(
    [string]$Payload = $env:MANGA_LENS_PAYLOAD,
    [string]$Output
)
$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
if (-not $Output) { $Output = Join-Path $root '.runtime\release-out' }
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $root 'target' }
$env:PATH = (Join-Path $HOME '.cargo\bin') + ';' + $env:PATH
$system32 = Join-Path $env:SystemRoot 'System32'

# One release build at a time: the export folder (.runtime\release-src) and the
# cargo target are shared. The OS frees the lock when this process ends, even
# after a crash.
New-Item -ItemType Directory -Force -Path (Join-Path $root '.runtime') | Out-Null
try { $buildLock = [IO.File]::Open((Join-Path $root '.runtime\release-src.lock'), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None) }
catch { throw 'Another release build is running (.runtime\release-src.lock is held). Wait for it to finish.' }
# Everything below runs inside try/finally: the lock is freed on success, on an
# error and on Ctrl+C, also in a long-lived PowerShell host.
try {

function Invoke-Checked([string]$What, [scriptblock]$Block) {
    & $Block
    if ($LASTEXITCODE -ne 0) { throw "$What failed (exit $LASTEXITCODE)." }
}

# Version, and a build that matches a commit.
$package = Get-Content -LiteralPath (Join-Path $root 'package.json') -Raw | ConvertFrom-Json
$version = $package.version
$channel = $package.release.channel
$iteration = [int]$package.release.iteration
if ($version -notmatch '^(\d+)\.(\d+)\.(\d+)$' -or $channel -notin @('alpha', 'beta', 'rc') -or $iteration -lt 1) { throw 'Invalid release version in package.json.' }
$parts = $Matches
$cargoVersion = (Select-String -LiteralPath (Join-Path $root 'crates\app\Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
if ($cargoVersion -ne $version) { throw "package.json ($version) and crates/app ($cargoVersion) disagree." }
$display = $version + ' ' + @{ alpha = 'Alpha'; beta = 'Beta'; rc = 'RC' }[$channel] + ' ' + $iteration
$tag = "v$version-$channel.$iteration"
Push-Location $root
try {
    $commit = & git rev-parse HEAD
    if ($LASTEXITCODE -ne 0 -or -not $commit) { throw 'Cannot read the commit of HEAD.' }
    $commit = "$commit".Trim()
    $dirty = & git status --porcelain --untracked-files=no
    if ($LASTEXITCODE -ne 0) { throw 'Cannot read the state of the working tree.' }
    if ($dirty) { throw 'Tracked files have changes. Commit first: the ZIP must match a commit.' }
} finally { Pop-Location }

$stage = Join-Path $root ('.runtime\release-build\' + $version + '-' + [Guid]::NewGuid().ToString('N'))
$portable = Join-Path $stage 'Manga-Lens-Local'
$app = Join-Path $portable 'app'
$cache = Join-Path $root '.runtime\release-cache'
New-Item -ItemType Directory -Force -Path $app, $cache, (Join-Path $portable 'runtimes\python') | Out-Null
Write-Host "Stage: $stage"

# 1. Python runtime, pinned; also validate the payload source mode up front.
$lock = Get-Content -LiteralPath (Join-Path $root 'packaging\runtime-lock.json') -Raw | ConvertFrom-Json
if ([string]::IsNullOrWhiteSpace($Payload)) { throw 'Give the background payload folder with -Payload or the MANGA_LENS_PAYLOAD environment variable.' }
$payloadApp = Join-Path $Payload 'app'
$hasBuiltManifest = Test-Path -LiteralPath (Join-Path $payloadApp 'payload.json') -PathType Leaf
$hasLegacyManifest = Test-Path -LiteralPath (Join-Path $payloadApp 'desktop\background-payload.json') -PathType Leaf
$useBuiltPayload = $hasBuiltManifest -and -not $hasLegacyManifest
if ($useBuiltPayload) {
    $builtVersion = $lock.payload.built.version
    if (-not $builtVersion) { throw 'packaging\runtime-lock.json has no payload.built.version.' }
    $payloadSource = "$builtVersion build payload, verified file by file"
} elseif ($hasLegacyManifest) {
    $payloadSource = '0.20.0 background payload, verified file by file'
} else {
    throw "Payload folder '$Payload' has neither app\payload.json (verified build) nor app\desktop\background-payload.json (legacy payload)."
}
$python = $lock.python
$archive = Join-Path $cache ('python-' + $python.sha256.Substring(0, 16) + '.tar.gz')
if (-not (Test-Path -LiteralPath $archive) -or (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant() -ne $python.sha256) {
    $partial = $archive + '.partial'
    Invoke-Checked 'Python download' { & (Join-Path $system32 'curl.exe') --disable --fail --silent --show-error --location --max-redirs 10 --connect-timeout 30 --speed-limit 1024 --speed-time 60 --proto '=https' --proto-redir '=https' --max-filesize $python.bytes --output $partial $python.url }
    if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash.ToLowerInvariant() -ne $python.sha256) { Remove-Item -LiteralPath $partial; throw 'Python runtime checksum mismatch.' }
    Move-Item -LiteralPath $partial -Destination $archive -Force
}
$tar = Join-Path $system32 'tar.exe'
$entries = & $tar -tf $archive
if ($LASTEXITCODE -ne 0) { throw 'Cannot list the Python archive.' }
foreach ($entry in $entries) { if ($entry -match '(^/|^[A-Za-z]:|(^|/)\.\.(/|$))' -or -not $entry.StartsWith('python/')) { throw "Unsafe entry in the Python archive: $entry" } }
$extracted = Join-Path $stage 'python-extracted'
New-Item -ItemType Directory -Path $extracted | Out-Null
Invoke-Checked 'Python extraction' { & $tar -xzf $archive -C $extracted }
Copy-Item -Path (Join-Path $extracted 'python\*') -Destination (Join-Path $portable 'runtimes\python') -Recurse -Force
Remove-Item -LiteralPath $extracted -Recurse -Force
$bundledPython = Join-Path $portable 'runtimes\python\python.exe'

# 1b. The committed tree. The checks above read tracked, unchanged files (equal
# to the commit); from here on every input comes from the export.
$source = Join-Path $root '.runtime\release-src'
if (Test-Path -LiteralPath $source) { Remove-Item -LiteralPath $source -Recurse -Force }
$exportLine = & $bundledPython -I -B (Join-Path $root 'scripts\release-source.py') export --repo $root --out $source
if ($LASTEXITCODE -ne 0) { throw 'Exporting the commit failed.' }
$exported = $exportLine | ConvertFrom-Json
if ($exported.commit -ne $commit) { throw "HEAD moved during the build ($commit, then $($exported.commit))." }
$commitTime = $exported.time
$sourceLock = Get-Content -LiteralPath (Join-Path $source 'packaging\runtime-lock.json') -Raw | ConvertFrom-Json
if ($sourceLock.python.sha256 -ne $python.sha256) { throw 'The Python runtime pin differs from the commit.' }
$sourcePackage = Get-Content -LiteralPath (Join-Path $source 'package.json') -Raw | ConvertFrom-Json
# Everything the build took from the working tree before the export must be
# what the commit says.
if ($sourcePackage.version -ne $version -or $sourcePackage.release.channel -ne $channel -or [int]$sourcePackage.release.iteration -ne $iteration) { throw 'package.json differs from the commit.' }
$sourceCargo = (Select-String -LiteralPath (Join-Path $source 'crates\app\Cargo.toml') -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
if ($sourceCargo -ne $version) { throw 'crates/app/Cargo.toml differs from the commit.' }
$sdk = $sourceLock.windowsSdk
if ($sdk -notmatch '^10\.0\.\d+\.\d+$') { throw 'packaging\runtime-lock.json has no valid windowsSdk.' }

# 2. Extension, built from this commit.
Push-Location $source
try { Invoke-Checked 'Extension build' { & node scripts/build.mjs } } finally { Pop-Location }
foreach ($browser in @('chromium', 'firefox')) { Copy-Item -LiteralPath (Join-Path $source "dist\$browser") -Destination (Join-Path $app "dist\$browser") -Recurse }

# 3. What the app reads at run time, nothing more.
Get-ChildItem -LiteralPath (Join-Path $source 'reader') -File -Recurse | ForEach-Object {
    $relative = $_.FullName.Substring((Join-Path $source 'reader').Length).TrimStart('\')
    $target = Join-Path $app ('reader\' + $relative)
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
    Copy-Item -LiteralPath $_.FullName -Destination $target
}
foreach ($file in @('THIRD_PARTY.md', 'CHANGELOG.md', 'README.md', 'README.vi.md')) { Copy-Item -LiteralPath (Join-Path $source $file) -Destination $app }
Push-Location $source
try { Invoke-Checked 'Rust license list' { & $bundledPython -I -B scripts\rust-licenses.py (Join-Path $app 'THIRD_PARTY-RUST.md') } } finally { Pop-Location }

# 4. Background payload: either from a pinned verified build (--built, default;
# wheels are already installed and pinned in payload.json so wheel download is
# skipped) or from a verified legacy payload (--source, replacing pinned wheels).
if ($useBuiltPayload) {
    Invoke-Checked 'Payload staging' { & $bundledPython -I -B (Join-Path $source 'scripts\stage-payload.py') --built $payloadApp --app $app --repo $source }
} else {
    $wheels = Join-Path $cache 'wheels'
    New-Item -ItemType Directory -Force -Path $wheels | Out-Null
    foreach ($wheel in $lock.wheels) {
        if ($wheel.file -notmatch '^[A-Za-z0-9._-]+\.whl$' -or $wheel.url -notlike 'https://files.pythonhosted.org/*') { throw "Unexpected wheel in runtime-lock.json: $($wheel.file)" }
        $target = Join-Path $wheels $wheel.file
        if (-not (Test-Path -LiteralPath $target) -or (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash.ToLowerInvariant() -ne $wheel.sha256) {
            $partial = $target + '.partial'
            Invoke-Checked 'Wheel download' { & (Join-Path $system32 'curl.exe') --disable --fail --silent --show-error --location --max-redirs 10 --connect-timeout 30 --speed-limit 1024 --speed-time 60 --proto '=https' --proto-redir '=https' --max-filesize $wheel.bytes --output $partial $wheel.url }
            if ((Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash.ToLowerInvariant() -ne $wheel.sha256) { Remove-Item -LiteralPath $partial; throw "Checksum mismatch: $($wheel.file)" }
            Move-Item -LiteralPath $partial -Destination $target -Force
        }
    }
    Invoke-Checked 'Payload staging' { & $bundledPython -I -B (Join-Path $source 'scripts\stage-payload.py') --source $payloadApp --app $app --repo $source --wheels $wheels }
}

# 5. MangaLens.exe and Uninstall.exe, with icon, version and manifest.
# rustc writes the path of every source file into the exe (for panic messages): name
# the folders of this machine neutrally. The last match wins, so inner folders come last.
# The encoded form takes paths with spaces; 0x1f separates the flags.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$env:CARGO_ENCODED_RUSTFLAGS = @("$HOME=home", "$cargoHome=cargo", "$root=manga-lens", "$source=manga-lens", "$env:CARGO_TARGET_DIR=target" | ForEach-Object { "--remap-path-prefix=$_" }) -join [char]0x1f
# rc.exe of the pinned SDK only (packaging\runtime-lock.json windowsSdk): a newer
# SDK must be chosen on purpose, by changing the pin in a commit.
$rc = Join-Path "${env:ProgramFiles(x86)}\Windows Kits\10\bin\$sdk\x64" 'rc.exe'
if (-not (Test-Path -LiteralPath $rc -PathType Leaf)) { throw "rc.exe of the pinned Windows SDK $sdk not found. Install that SDK, or change windowsSdk in packaging\runtime-lock.json in a commit." }
Push-Location $source
try { Invoke-Checked 'Icon' { & node scripts/make-icon.mjs (Join-Path $stage 'MangaLens.ico') ui-kit/brand/manga-lens-16.png ui-kit/brand/manga-lens-24.png ui-kit/brand/manga-lens-32.png ui-kit/brand/manga-lens-48.png ui-kit/brand/manga-lens-64.png ui-kit/brand/manga-lens-128.png ui-kit/brand/manga-lens-256.png } } finally { Pop-Location }
foreach ($exe in @(@{ Name = 'MangaLens'; Description = 'Manga Lens' }, @{ Name = 'Uninstall'; Description = 'Manga Lens uninstaller' })) {
    $name = $exe.Name
    $fill = { param($text) $text.Replace('{{NAME}}', $name).Replace('{{FILE_VERSION}}', "$version.0").Replace('{{DESCRIPTION}}', $exe.Description).Replace('{{DISPLAY}}', $display).Replace('{{V1}}', $parts[1]).Replace('{{V2}}', $parts[2]).Replace('{{V3}}', $parts[3]) }
    [IO.File]::WriteAllText((Join-Path $stage "$name.manifest"), (& $fill ([IO.File]::ReadAllText((Join-Path $source 'packaging\app.manifest')))), [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $stage "$name.rc"), (& $fill ([IO.File]::ReadAllText((Join-Path $source 'packaging\app.rc')))), [Text.ASCIIEncoding]::new())
    Push-Location $stage
    try { Invoke-Checked "$name resources" { & $rc /nologo /fo "$name.res" "$name.rc" } } finally { Pop-Location }
    # /Brepro: no link time in the PE header, so the same commit links the same exe.
    Push-Location $source
    try { Invoke-Checked "$name build" { & cargo rustc --locked --release -p manga-lens-app --bin $name -- -C ("link-arg=" + (Join-Path $stage "$name.res")) -C 'link-arg=/Brepro' } } finally { Pop-Location }
    Copy-Item -LiteralPath (Join-Path $env:CARGO_TARGET_DIR "release\$name.exe") -Destination (Join-Path $portable "$name.exe")
}

# 6. Guide, manifest, file list.
[IO.File]::WriteAllText((Join-Path $portable 'START-HERE.html'), ([IO.File]::ReadAllText((Join-Path $source 'packaging\START-HERE.html'))).Replace('{{APP_VERSION}}', $display), [Text.UTF8Encoding]::new($false))
# The tools that made this build (rust-toolchain.toml picks Rust in the source folder).
Push-Location $source
try {
    $rustcVersion = & rustc -V
    if ($LASTEXITCODE -ne 0 -or -not $rustcVersion) { throw 'Cannot read the Rust version.' }
    $cargoTool = & cargo -V
    if ($LASTEXITCODE -ne 0 -or -not $cargoTool) { throw 'Cannot read the cargo version.' }
    $nodeVersion = & node -v
    if ($LASTEXITCODE -ne 0 -or -not $nodeVersion) { throw 'Cannot read the Node version.' }
    $tools = [ordered]@{ rustc = "$rustcVersion".Trim(); cargo = "$cargoTool".Trim(); node = "$nodeVersion".Trim(); windowsSdk = $sdk }
} finally { Pop-Location }
$manifest = [ordered]@{
    product = 'manga-lens'; version = $version; release = $tag; displayVersion = $display; platform = 'windows-x64'; beta = ($channel -ne 'rc')
    sourceCommit = $commit; python = $python; modelsBundled = @('detector', 'ocr', 'restorer'); translationModelBundled = $false
    payloadSource = $payloadSource; tools = $tools
}
[IO.File]::WriteAllText((Join-Path $portable 'portable-manifest.json'), ($manifest | ConvertTo-Json -Depth 6), [Text.UTF8Encoding]::new($false))
$sums = Get-ChildItem -LiteralPath $portable -File -Recurse | Sort-Object FullName | ForEach-Object {
    (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() + '  ' + $_.FullName.Substring($portable.Length + 1).Replace('\', '/')
}
[IO.File]::WriteAllLines((Join-Path $portable 'FILES-SHA256SUMS.txt'), [string[]]$sums, [Text.UTF8Encoding]::new($false))

# 7. The uninstaller accepts this exact layout.
$check = Start-Process -FilePath (Join-Path $portable 'Uninstall.exe') -ArgumentList '--validate' -Wait -PassThru
if ($check.ExitCode -ne 0) { throw 'Uninstall.exe --validate refused the staged portable.' }

# 8. ZIP files, by the pinned Python (scripts/write-zip.py): sorted entries, the
# commit time on every entry. Written and verified inside the stage; only a
# verified set reaches the output folder.
$staged = Join-Path $stage 'release'
New-Item -ItemType Directory -Force -Path $staged | Out-Null
# --prefix=<value> as one argument: PowerShell 5.1 drops an empty argument.
function Write-Zip([string]$From, [string]$Destination, [string]$Prefix) {
    Invoke-Checked "ZIP $Destination" { & $bundledPython -I -B (Join-Path $source 'scripts\write-zip.py') --source $From --dest $Destination "--prefix=$Prefix" --time $commitTime }
}
$zips = @(
    @{ Source = $portable; Name = "manga-lens-local-windows-x64-$version.zip"; Prefix = 'Manga-Lens-Local/' },
    @{ Source = (Join-Path $app 'dist\chromium'); Name = "manga-lens-chromium-$version.zip"; Prefix = '' },
    @{ Source = (Join-Path $app 'dist\firefox'); Name = "manga-lens-firefox-$version.zip"; Prefix = '' }
)
foreach ($zip in $zips) { Write-Host "Zipping $($zip.Name)"; Write-Zip $zip.Source (Join-Path $staged $zip.Name) $zip.Prefix }
$lines = foreach ($zip in $zips) { (Get-FileHash -LiteralPath (Join-Path $staged $zip.Name) -Algorithm SHA256).Hash.ToLowerInvariant() + '  ' + $zip.Name }
$sumsName = "SHA256SUMS-$version.txt"
[IO.File]::WriteAllLines((Join-Path $staged $sumsName), [string[]]$lines, [Text.UTF8Encoding]::new($false))

# 9. Check the ZIPs as a user would receive them, before they leave the stage.
Invoke-Checked 'Release verification' { & $bundledPython -I -B (Join-Path $source 'scripts\verify-release.py') --output $staged --version $version --commit $commit }

# 10. Into the output folder; an earlier build of the same version is kept, never overwritten.
New-Item -ItemType Directory -Force -Path $Output | Out-Null
foreach ($name in @($zips | ForEach-Object { $_.Name }) + $sumsName) {
    $target = Join-Path $Output $name
    if (Test-Path -LiteralPath $target) { Move-Item -LiteralPath $target -Destination ($target + '.previous-' + [Guid]::NewGuid().ToString('N')) }
    Move-Item -LiteralPath (Join-Path $staged $name) -Destination $Output
}
} finally { $buildLock.Dispose() }
[pscustomobject]@{ version = $display; commit = $commit; stage = $stage; output = $Output; zip = (Join-Path $Output $zips[0].Name); sha256 = ($lines[0] -split '  ')[0] } | ConvertTo-Json
